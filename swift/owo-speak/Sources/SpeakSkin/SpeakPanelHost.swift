import AppKit
import ApplicationServices
import CoreGraphics
import Darwin
import Foundation
import OwoSpeakCore

/// Smooth exponential attack/release envelope for live 8-band microphone waveform bars.
public struct WaveformBandSmoother: Sendable, Equatable {
    public let attack: Float
    public let release: Float
    public private(set) var bands: [Float]

    public init(attack: Float = 0.55, release: Float = 0.18) {
        self.attack = min(max(attack, 0.01), 1.0)
        self.release = min(max(release, 0.01), 1.0)
        self.bands = [Float](repeating: 0.0, count: 8)
    }

    @discardableResult
    public mutating func step(toward target: [Float]) -> [Float] {
        let normalized = SpeakState.normalizedBands(target)
        for idx in 0..<8 {
            let t = normalized[idx]
            let cur = bands[idx]
            let alpha = t >= cur ? attack : release
            bands[idx] = cur + (t - cur) * alpha
        }
        return bands
    }

    public mutating func snap(to target: [Float]) {
        bands = SpeakState.normalizedBands(target)
    }

    public mutating func reset() {
        bands = [Float](repeating: 0.0, count: 8)
    }
}

/// Owns a main-queue `DispatchSourceTimer` and cancels it automatically on deallocation.
private final class MainAnimationTimerBox: @unchecked Sendable {
    let intervalMs: Int
    private let timer: DispatchSourceTimer

    init(intervalMs: Int, handler: @escaping @MainActor @Sendable () -> Void) {
        self.intervalMs = intervalMs
        self.timer = SpeakDetachedDispatch.makeMainRepeatingTimer(intervalMs: intervalMs, handler: handler)
    }

    func cancel() {
        timer.cancel()
    }

    deinit {
        timer.cancel()
    }
}

/// Adapter A (Live Display): floating non-activating `NSPanel` host bound strictly to `SpeakSkin` + `SpeakState`.
///
/// Zero coupling to ASR, XPC, audio capture, or vault modules — communicates back only via action closures.
@MainActor
public final class SpeakPanelHost {
    public static let envelopeWidth: CGFloat = 336.0
    public static let envelopeHeight: CGFloat = 80.0
    public static let canvasInsetX: CGFloat = 8.0
    public static let canvasInsetY: CGFloat = 8.0
    public static let morphFrameIntervalMs = 16
    public static let activeFrameIntervalMs = 33
    public static let idleFrameIntervalMs = 166
    public static let idlePanelAlpha: CGFloat = 0.72
    public static let activePanelAlpha: CGFloat = 1.0
    public static let wakeTransitionDuration: TimeInterval = 0.18
    public static let settleTransitionDuration: TimeInterval = 0.35
    public static let defaultAlphaTransitionDuration: TimeInterval = 0.20
    public static let hoverExitGraceDuration: TimeInterval = 2.0
    public static let listeningLiftOffsetY: CGFloat = 4.0
    public static let dragThresholdPoints: CGFloat = 4.0

    private let panel: NSPanel
    private let vibrancyView: NSVisualEffectView
    private let canvasView: SpeakSkinCanvasView
    private let layout: SpeakSkinLayout
    private let hoverExitDelaySeconds: TimeInterval
    private let hoverExitTimerFactory: DoneAutoResetScheduler.TimerFactory
    private var currentSkin: any SpeakSkin
    private var currentState: SpeakState = .idle
    private var currentMeetingActive = false
    private var currentPosition: SpeakPanelPosition
    private var morphAnimator: SpeakPillMorphAnimator
    private var latestMorphSnapshot: SpeakPillMorphSnapshot
    private var isVisible = false
    private var isPointerHovered = false
    private var hoverExitGeneration: UInt64 = 0
    private var cancelPendingHoverExit: (@MainActor () -> Void)?
    private var appliedLiftOffsetY: CGFloat = 0.0
    private var restingOriginY: CGFloat
    private var stateChangedAtNs: UInt64 = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
    private var animationTimer: MainAnimationTimerBox?
    private var waveformSmoother = WaveformBandSmoother()
    private var targetListeningBands: [Float] = [Float](repeating: 0.0, count: 8)
    private var shadowNeedsInvalidationOnSettle = false

    public var onCancelTap: @MainActor () -> Void
    public var onStatusTap: @MainActor () -> Void
    public var onStartDictation: @MainActor () -> Void
    public var onStartMeeting: @MainActor () -> Void

    public var appliedSkinID: SpeakSkinID { currentSkin.id }
    public var appliedState: SpeakState { currentState }
    public var isMeetingActive: Bool { currentMeetingActive }
    public var appliedPosition: SpeakPanelPosition { currentPosition }
    public var appliedPresentationMode: SpeakPillPresentationMode { morphAnimator.targetMode }
    public var appliedPresentation: SpeakPillPresentation {
        morphAnimator.targetMode == .minimized ? .collapsed : .full
    }
    public var currentMorphSnapshot: SpeakPillMorphSnapshot { latestMorphSnapshot }
    public var lastMorphTimestampMs: UInt64 { morphAnimator.lastTimestampMs }
    public var isMorphAnimating: Bool { morphAnimator.isAnimating(at: Self.nowUptimeMs()) }
    public var hasPendingHoverExit: Bool { cancelPendingHoverExit != nil }
    public var appliedLiftOffset: CGFloat { appliedLiftOffsetY }
    public var currentPanelAlpha: CGFloat { panel.alphaValue }
    public var isHovered: Bool { isPointerHovered }
    public var panelFrame: NSRect { panel.frame }
    public var vibrancyFrame: NSRect { vibrancyView.frame }
    public var vibrancyCornerRadius: CGFloat { vibrancyView.layer?.cornerRadius ?? 0.0 }
    public var isAnimationTimerRunning: Bool { animationTimer != nil }
    public var activeAnimationIntervalMs: Int? { animationTimer?.intervalMs }
    public var displayedWaveformBands: [Float] { waveformSmoother.bands }

    private static func nowUptimeMs() -> UInt64 {
        Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1_000_000
    }

    /// Computes a cleanly centered frame near the bottom edge of `visibleFrame` (above the Dock, clamped inside `visibleFrame`).
    public static func bottomCenterFrame(
        for layout: SpeakSkinLayout,
        in visibleFrame: NSRect,
        bottomMargin: CGFloat = 14.0
    ) -> NSRect {
        let x = (visibleFrame.midX - layout.width / 2.0).rounded()
        let minY = visibleFrame.minY
        let maxY = max(minY, visibleFrame.maxY - layout.height)
        let y = max(minY, min(maxY, minY + bottomMargin)).rounded()
        return NSRect(x: x, y: y, width: layout.width, height: layout.height)
    }

    /// Computes a cleanly centered frame near the top edge of `visibleFrame` (clamped inside `visibleFrame`).
    public static func topCenterFrame(
        for layout: SpeakSkinLayout,
        in visibleFrame: NSRect,
        topMargin: CGFloat = 24.0
    ) -> NSRect {
        let x = (visibleFrame.midX - layout.width / 2.0).rounded()
        let maxY = visibleFrame.maxY - layout.height
        let minY = visibleFrame.minY
        let y = max(minY, min(maxY, maxY - topMargin)).rounded()
        return NSRect(x: x, y: y, width: layout.width, height: layout.height)
    }

    /// Computes the fixed `336×80` outer `NSPanel` envelope centered on the bottom/top docked `320×64` canvas.
    public static func panelEnvelopeFrame(
        for layout: SpeakSkinLayout,
        position: SpeakPanelPosition,
        in visibleFrame: NSRect
    ) -> NSRect {
        let inner = dockedFrame(for: position, layout: layout, in: visibleFrame)
        let width = max(envelopeWidth, CGFloat(layout.width) + canvasInsetX * 2.0)
        let height = max(envelopeHeight, CGFloat(layout.height) + canvasInsetY * 2.0)
        let rawX = (inner.midX - width / 2.0).rounded()
        let rawY = (inner.midY - height / 2.0).rounded()
        let clampedX = max(visibleFrame.minX, min(max(visibleFrame.minX, visibleFrame.maxX - width), rawX))
        let clampedY = max(visibleFrame.minY, min(max(visibleFrame.minY, visibleFrame.maxY - height), rawY))
        return NSRect(x: clampedX, y: clampedY, width: width, height: height)
    }

    /// Pure Wispr Flow-style opacity policy: `0.72` while `.idle` (no meeting) and unhovered, `1.0` on hover or any active state.
    public static func targetPanelAlpha(
        state: SpeakState,
        isHovered: Bool,
        isMeetingActive: Bool = false
    ) -> CGFloat {
        if isHovered || isMeetingActive {
            return activePanelAlpha
        }
        if case .idle = state {
            return idlePanelAlpha
        }
        return activePanelAlpha
    }

    /// Transition duration policy: snappy `0.18s` wake, smooth `0.35s` ease-out settle from `.done` -> `.idle`.
    public static func alphaTransitionDuration(from previous: SpeakState, to next: SpeakState, isHovered: Bool) -> TimeInterval {
        if case .done = previous, case .idle = next, !isHovered {
            return settleTransitionDuration
        }
        if next.isListening || isHovered {
            return wakeTransitionDuration
        }
        return defaultAlphaTransitionDuration
    }

    /// Explicit 3-state presentation mode driven cleanly from `(SpeakState, isMeetingActive, isHovered)`.
    public static func targetPresentationMode(
        state: SpeakState,
        isMeetingActive: Bool = false,
        isHovered: Bool
    ) -> SpeakPillPresentationMode {
        if isMeetingActive {
            return .expanded
        }
        switch state {
        case .listening, .transcribing, .done, .error:
            return .expanded
        case .idle:
            return isHovered ? .hoverActions : .minimized
        }
    }

    /// Legacy 2-state presentation helper backed by `targetPresentationMode`.
    public static func targetPresentation(state: SpeakState, isHovered: Bool) -> SpeakPillPresentation {
        targetPresentationMode(state: state, isMeetingActive: false, isHovered: isHovered) == .minimized
            ? .collapsed
            : .full
    }

    /// Subtle `+4pt` upward float while `.listening` (zero when `reduceMotion`).
    public static func targetLiftOffsetY(for state: SpeakState, reduceMotion: Bool) -> CGFloat {
        guard !reduceMotion else { return 0.0 }
        if case .listening = state {
            return listeningLiftOffsetY
        }
        return 0.0
    }

    /// Pure `4pt` pointer drag threshold separating crisp clicks from pill drags.
    public static func exceedsDragThreshold(from start: NSPoint, to current: NSPoint) -> Bool {
        hypot(current.x - start.x, current.y - start.y) >= dragThresholdPoints
    }

    private static func dockedFrame(
        for position: SpeakPanelPosition,
        layout: SpeakSkinLayout,
        in visibleFrame: NSRect
    ) -> NSRect {
        switch position {
        case .bottom:
            return bottomCenterFrame(for: layout, in: visibleFrame)
        case .top:
            return topCenterFrame(for: layout, in: visibleFrame)
        }
    }

    public init(
        skin: any SpeakSkin,
        layout: SpeakSkinLayout = SpeakSkinLayout(),
        position: SpeakPanelPosition = .bottom,
        onCancelTap: @escaping @MainActor () -> Void = {},
        onStatusTap: @escaping @MainActor () -> Void = {},
        onStartDictation: @escaping @MainActor () -> Void = {},
        onStartMeeting: @escaping @MainActor () -> Void = {},
        hoverExitDelaySeconds: TimeInterval = SpeakPanelHost.hoverExitGraceDuration,
        hoverExitTimerFactory: @escaping DoneAutoResetScheduler.TimerFactory = DoneAutoResetScheduler.defaultTimerFactory
    ) {
        self.currentSkin = skin
        self.layout = layout
        self.currentPosition = position
        self.hoverExitDelaySeconds = hoverExitDelaySeconds
        self.hoverExitTimerFactory = hoverExitTimerFactory
        self.onCancelTap = onCancelTap
        self.onStatusTap = onStatusTap
        self.onStartDictation = onStartDictation
        self.onStartMeeting = onStartMeeting

        let nowMs = Self.nowUptimeMs()
        let initialAnimator = SpeakPillMorphAnimator(
            initialMode: .expanded,
            isFun: skin.usesPixelAssets,
            anchor: position,
            nowMs: nowMs
        )
        let initialMorph = initialAnimator.evaluate(at: nowMs)
        self.morphAnimator = initialAnimator
        self.latestMorphSnapshot = initialMorph

        let envelopeBounds = NSRect(
            x: 0,
            y: 0,
            width: max(Self.envelopeWidth, CGFloat(layout.width) + Self.canvasInsetX * 2.0),
            height: max(Self.envelopeHeight, CGFloat(layout.height) + Self.canvasInsetY * 2.0)
        )
        let initialFrame: NSRect
        if let visibleFrame = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            initialFrame = Self.panelEnvelopeFrame(for: layout, position: position, in: visibleFrame)
        } else {
            initialFrame = envelopeBounds
        }
        let panel = NSPanel(
            contentRect: initialFrame,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: true
        )
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.isReleasedWhenClosed = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.alphaValue = Self.targetPanelAlpha(state: .idle, isHovered: false, isMeetingActive: false)

        let pill = layout.morphPillRect(for: initialMorph)
        let pillFrame = Self.appKitRect(forCanvasRect: pill, inEnvelopeHeight: envelopeBounds.height)
        let vibrancy = NSVisualEffectView(frame: pillFrame)
        vibrancy.material = .hudWindow
        vibrancy.blendingMode = .behindWindow
        vibrancy.state = .active
        vibrancy.wantsLayer = true
        vibrancy.layer?.cornerRadius = CGFloat(initialMorph.cornerRadius)
        vibrancy.layer?.masksToBounds = true
        vibrancy.appearance = NSAppearance(named: skin.isLightAppearance ? .aqua : .darkAqua)
        vibrancy.isHidden = !skin.prefersVibrancy

        let canvas = SpeakSkinCanvasView(
            frame: envelopeBounds,
            layout: layout,
            canvasInsetX: Self.canvasInsetX,
            canvasInsetY: Self.canvasInsetY
        )
        canvas.wantsLayer = true
        canvas.layer?.backgroundColor = NSColor.clear.cgColor
        canvas.update(skin: skin, state: .idle, phaseMs: 0, morph: initialMorph)

        let root = SpeakPanelRootView(frame: envelopeBounds, canvasView: canvas)
        root.wantsLayer = true
        root.addSubview(vibrancy)
        root.addSubview(canvas)
        panel.contentView = root

        self.panel = panel
        self.vibrancyView = vibrancy
        self.canvasView = canvas
        self.restingOriginY = initialFrame.origin.y
        canvas.onCancelTap = { [weak self] in self?.onCancelTap() }
        canvas.onStatusTap = { [weak self] in self?.onStatusTap() }
        canvas.onStartDictation = { [weak self] in self?.onStartDictation() }
        canvas.onStartMeeting = { [weak self] in self?.onStartMeeting() }
        canvas.onHoverChange = { [weak self] hovered in self?.handlePointerHoverChanged(hovered) }
        canvas.onHoverActionChange = { [weak self] actionID in self?.setHoveredActionID(actionID) }
        canvas.onPointerInteraction = { [weak self] in self?.handlePointerInteraction() }
        canvas.onWindowOriginDragged = { [weak self] origin in
            guard let self else { return }
            self.restingOriginY = origin.y - self.appliedLiftOffsetY
        }
    }

    private static func appKitRect(forCanvasRect rect: LayoutRect, inEnvelopeHeight envelopeHeight: CGFloat) -> NSRect {
        let flippedX = canvasInsetX + CGFloat(rect.x)
        let flippedY = canvasInsetY + CGFloat(rect.y)
        return NSRect(
            x: flippedX,
            y: envelopeHeight - flippedY - CGFloat(rect.height),
            width: CGFloat(rect.width),
            height: CGFloat(rect.height)
        )
    }

    public func positionTopCenter(on screen: NSScreen? = NSScreen.main ?? NSScreen.screens.first) {
        applyPosition(.top, on: screen)
    }

    public func positionBottomCenter(on screen: NSScreen? = NSScreen.main ?? NSScreen.screens.first) {
        applyPosition(.bottom, on: screen)
    }

    public func applyPosition(
        _ position: SpeakPanelPosition,
        on screen: NSScreen? = NSScreen.main ?? NSScreen.screens.first
    ) {
        currentPosition = position
        let nowMs = Self.nowUptimeMs()
        morphAnimator.setStyle(
            isFun: currentSkin.usesPixelAssets,
            anchor: position,
            reduceMotion: currentSkin.reduceMotion,
            nowMs: nowMs
        )
        latestMorphSnapshot = morphAnimator.snapshot(at: nowMs)
        syncVibrancyGeometry(for: latestMorphSnapshot)
        redrawCurrentFrame()

        guard let visibleFrame = screen?.visibleFrame else { return }
        var target = Self.panelEnvelopeFrame(for: layout, position: position, in: visibleFrame)
        restingOriginY = target.origin.y
        target.origin.y += appliedLiftOffsetY
        panel.setFrame(target, display: false)
    }

    private var isIdleWithoutMeeting: Bool {
        guard !currentMeetingActive else { return false }
        if case .idle = currentState {
            return true
        }
        return false
    }

    /// Handles pointer hover enter/exit from the tracking area with a `2.0s` non-interaction auto-collapse timer.
    public func handlePointerHoverChanged(_ hovered: Bool) {
        if hovered {
            applyHoverState(true)
            if isIdleWithoutMeeting {
                scheduleHoverExitGraceTimer()
            } else {
                cancelHoverExitGraceTimer()
            }
            return
        }
        guard isPointerHovered else { return }
        if isIdleWithoutMeeting {
            scheduleHoverExitGraceTimer()
        } else {
            cancelHoverExitGraceTimer()
            applyHoverState(false)
        }
    }

    /// Resets the `2.0s` non-interaction auto-collapse timer on pointer movement or interaction inside the hover pill.
    public func handlePointerInteraction() {
        guard isPointerHovered else { return }
        if isIdleWithoutMeeting {
            scheduleHoverExitGraceTimer()
        } else {
            cancelHoverExitGraceTimer()
        }
    }

    /// Sets hovered state directly (`immediate: true` cancels hysteresis for deterministic synchronous callers).
    public func setHovered(_ hovered: Bool, immediate: Bool = true) {
        if !immediate {
            handlePointerHoverChanged(hovered)
            return
        }
        cancelHoverExitGraceTimer()
        applyHoverState(hovered)
    }

    private func applyHoverState(_ hovered: Bool) {
        guard isPointerHovered != hovered else { return }
        isPointerHovered = hovered
        if !hovered {
            morphAnimator.setHoveredActionID(nil)
        }
        syncPresentationMorph(animated: true)
        syncPanelAlpha(from: currentState, to: currentState, animated: true)
        syncAnimationTimer()
        redrawCurrentFrame()
    }

    private func scheduleHoverExitGraceTimer() {
        cancelHoverExitGraceTimer()
        guard isIdleWithoutMeeting else { return }
        hoverExitGeneration &+= 1
        let expected = hoverExitGeneration
        cancelPendingHoverExit = hoverExitTimerFactory(hoverExitDelaySeconds) { [weak self] in
            guard let self, self.hoverExitGeneration == expected else { return }
            self.cancelPendingHoverExit = nil
            guard self.isIdleWithoutMeeting else { return }
            self.applyHoverState(false)
        }
    }

    private func cancelHoverExitGraceTimer() {
        hoverExitGeneration &+= 1
        let pending = cancelPendingHoverExit
        cancelPendingHoverExit = nil
        pending?()
    }

    private func setHoveredActionID(_ actionID: String?) {
        guard morphAnimator.hoveredActionID != actionID else { return }
        morphAnimator.setHoveredActionID(actionID)
        latestMorphSnapshot = morphAnimator.snapshot(at: Self.nowUptimeMs())
        redrawCurrentFrame()
    }

    /// Deterministic click dispatcher in canonical `320×64` canvas coordinates (reused by tests and `mouseDown`).
    @discardableResult
    public func handleClick(atCanvasPoint point: CGPoint) -> String? {
        guard let hit = layout.hitTest(
            x: Double(point.x),
            y: Double(point.y),
            mode: morphAnimator.targetMode,
            anchor: currentPosition
        ) else {
            return nil
        }
        switch hit.id {
        case SpeakSkinLayout.hoverDictateButtonID:
            onStartDictation()
        case SpeakSkinLayout.hoverMeetingButtonID:
            onStartMeeting()
        case "cancel_button":
            onCancelTap()
        case "status_badge":
            onStatusTap()
        case "pill_container":
            if morphAnimator.targetMode != .hoverActions {
                onStatusTap()
            }
        default:
            break
        }
        handlePointerInteraction()
        return hit.id
    }

    /// Advances the morph interpolator to an explicit uptime timestamp (used by the 60fps tick and unit tests).
    public func advanceMorph(toUptimeMs nowMs: UInt64) {
        let wasAnimating = !latestMorphSnapshot.isSettled
        latestMorphSnapshot = morphAnimator.snapshot(at: nowMs)
        syncVibrancyGeometry(for: latestMorphSnapshot)
        if wasAnimating && latestMorphSnapshot.isSettled && shadowNeedsInvalidationOnSettle {
            shadowNeedsInvalidationOnSettle = false
            panel.invalidateShadow()
        }
        syncAnimationTimer(nowMs: nowMs)
        redrawCurrentFrame()
    }

    public func apply(skin: any SpeakSkin) {
        let previousSkinID = currentSkin.id
        let previousVibrancy = currentSkin.prefersVibrancy
        let previousLight = currentSkin.isLightAppearance
        currentSkin = skin
        vibrancyView.isHidden = !skin.prefersVibrancy
        if skin.isLightAppearance != previousLight {
            vibrancyView.appearance = NSAppearance(named: skin.isLightAppearance ? .aqua : .darkAqua)
        }
        if skin.id != previousSkinID || skin.prefersVibrancy != previousVibrancy {
            panel.invalidateShadow()
        }
        if skin.reduceMotion {
            waveformSmoother.snap(to: targetListeningBands)
        }
        let nowMs = Self.nowUptimeMs()
        morphAnimator.setStyle(
            isFun: skin.usesPixelAssets,
            anchor: currentPosition,
            reduceMotion: skin.reduceMotion,
            nowMs: nowMs
        )
        syncPresentationMorph(animated: false)
        syncLiftOffset(from: currentState, to: currentState, animated: false)
        syncPanelAlpha(from: currentState, to: currentState, animated: false)
        syncAnimationTimer(nowMs: nowMs)
        redrawCurrentFrame()
    }

    public func apply(state: SpeakState, isMeetingActive: Bool = false) {
        let previous = currentState
        let wasIdleWithoutMeeting = isIdleWithoutMeeting
        currentState = state
        currentMeetingActive = isMeetingActive
        if !isIdleWithoutMeeting {
            cancelHoverExitGraceTimer()
        } else if !wasIdleWithoutMeeting && isPointerHovered {
            scheduleHoverExitGraceTimer()
        }
        if state.kindName != previous.kindName {
            stateChangedAtNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        }
        if case .listening(let rmsBands, _, _) = state {
            targetListeningBands = SpeakState.normalizedBands(rmsBands)
            if currentSkin.reduceMotion {
                waveformSmoother.snap(to: targetListeningBands)
            } else {
                waveformSmoother.step(toward: targetListeningBands)
            }
        } else {
            targetListeningBands = [Float](repeating: 0.0, count: 8)
            waveformSmoother.reset()
        }
        syncPresentationMorph(animated: true)
        syncLiftOffset(from: previous, to: state, animated: true)
        syncPanelAlpha(from: previous, to: state, animated: true)
        syncAnimationTimer()
        redrawCurrentFrame()
    }

    public func show() {
        isVisible = true
        stateChangedAtNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        syncPresentationMorph(animated: false)
        syncLiftOffset(from: currentState, to: currentState, animated: false)
        syncPanelAlpha(from: currentState, to: currentState, animated: false)
        panel.orderFrontRegardless()
        syncAnimationTimer()
        redrawCurrentFrame()
    }

    public func hide() {
        isVisible = false
        cancelHoverExitGraceTimer()
        isPointerHovered = false
        morphAnimator.setHoveredActionID(nil)
        stopAnimationTimer()
        syncLiftOffset(from: currentState, to: .idle, animated: false)
        syncPanelAlpha(from: currentState, to: currentState, animated: false)
        panel.orderOut(nil)
    }

    private func desiredIntervalMs(nowMs: UInt64) -> Int? {
        guard isVisible, !currentSkin.reduceMotion else { return nil }
        if morphAnimator.isAnimating(at: nowMs) {
            return Self.morphFrameIntervalMs
        }
        if currentMeetingActive {
            return Self.activeFrameIntervalMs
        }
        switch currentState {
        case .idle:
            // Stop the redraw timer while idle to avoid continuous AppKit display flushes.
            return nil
        case .listening, .transcribing, .done, .error:
            return Self.activeFrameIntervalMs
        }
    }

    private func syncAnimationTimer(nowMs: UInt64 = SpeakPanelHost.nowUptimeMs()) {
        guard let desired = desiredIntervalMs(nowMs: nowMs) else {
            stopAnimationTimer()
            return
        }
        if animationTimer?.intervalMs == desired {
            return
        }
        stopAnimationTimer()
        animationTimer = MainAnimationTimerBox(intervalMs: desired) { [weak self] in
            self?.handleAnimationTick()
        }
    }

    private func stopAnimationTimer() {
        animationTimer?.cancel()
        animationTimer = nil
    }

    private func handleAnimationTick() {
        guard isVisible, !currentSkin.reduceMotion else {
            stopAnimationTimer()
            return
        }
        if case .listening = currentState {
            waveformSmoother.step(toward: targetListeningBands)
        }
        advanceMorph(toUptimeMs: Self.nowUptimeMs())
    }

    private func currentPhaseMs() -> UInt64 {
        guard !currentSkin.reduceMotion else { return 0 }
        let nowNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        return nowNs >= stateChangedAtNs ? ((nowNs - stateChangedAtNs) / 1_000_000) : 0
    }

    private func renderStateForDisplay() -> SpeakState {
        if case .listening(_, let elapsedMs, let activeTarget) = currentState {
            return .listening(rmsBands: waveformSmoother.bands, elapsedMs: elapsedMs, activeTarget: activeTarget)
        }
        return currentState
    }

    private func syncPresentationMorph(animated: Bool) {
        let nowMs = Self.nowUptimeMs()
        let target: SpeakPillPresentationMode = isVisible
            ? Self.targetPresentationMode(
                state: currentState,
                isMeetingActive: currentMeetingActive,
                isHovered: isPointerHovered
            )
            : .expanded
        let previousTarget = morphAnimator.targetMode
        if target != .hoverActions {
            morphAnimator.setHoveredActionID(nil)
        }
        let shouldSnap = !animated || currentSkin.reduceMotion || !isVisible
        if shouldSnap {
            morphAnimator.snap(to: target, nowMs: nowMs)
            shadowNeedsInvalidationOnSettle = false
        } else {
            morphAnimator.transition(to: target, nowMs: nowMs, reduceMotion: false)
            if target != previousTarget {
                shadowNeedsInvalidationOnSettle = true
            }
        }
        latestMorphSnapshot = morphAnimator.snapshot(at: nowMs)
        syncVibrancyGeometry(for: latestMorphSnapshot)
        if target != previousTarget && latestMorphSnapshot.isSettled {
            panel.invalidateShadow()
        }
    }

    private func syncVibrancyGeometry(for morph: SpeakPillMorphSnapshot) {
        let drawnRect = layout.morphPillRect(for: morph)
        let envelopeH = panel.contentView?.bounds.height ?? Self.envelopeHeight
        let appKitFrame = Self.appKitRect(forCanvasRect: drawnRect, inEnvelopeHeight: envelopeH)
        let clampedRadius = CGFloat(min(morph.cornerRadius, drawnRect.height / 2.0))
        vibrancyView.frame = appKitFrame
        vibrancyView.layer?.cornerRadius = clampedRadius
        // Hide macOS vibrancy during settled deep-obsidian `.minimized` bar so light wallpapers cannot bleed through.
        vibrancyView.isHidden = !currentSkin.prefersVibrancy || (morph.isSettled && morph.mode == .minimized)
    }

    private func syncLiftOffset(from previous: SpeakState, to next: SpeakState, animated: Bool) {
        let targetLift = Self.targetLiftOffsetY(for: next, reduceMotion: currentSkin.reduceMotion)
        let deltaY = targetLift - appliedLiftOffsetY
        guard abs(deltaY) > 0.001 else { return }
        appliedLiftOffsetY = targetLift
        let nextOrigin = NSPoint(x: panel.frame.origin.x, y: (restingOriginY + targetLift).rounded())
        if !animated || currentSkin.reduceMotion || !isVisible {
            panel.setFrameOrigin(nextOrigin)
            return
        }
        let duration = Self.alphaTransitionDuration(from: previous, to: next, isHovered: isPointerHovered)
        NSAnimationContext.runAnimationGroup { context in
            context.duration = duration
            context.allowsImplicitAnimation = true
            panel.animator().setFrameOrigin(nextOrigin)
        }
    }

    private func syncPanelAlpha(from previous: SpeakState, to next: SpeakState, animated: Bool) {
        let target = Self.targetPanelAlpha(
            state: next,
            isHovered: isPointerHovered,
            isMeetingActive: currentMeetingActive
        )
        if !animated || currentSkin.reduceMotion || !isVisible {
            panel.alphaValue = target
            return
        }
        let duration = Self.alphaTransitionDuration(from: previous, to: next, isHovered: isPointerHovered)
        NSAnimationContext.runAnimationGroup { context in
            context.duration = duration
            context.allowsImplicitAnimation = true
            panel.animator().alphaValue = target
        }
    }

    private func redrawCurrentFrame() {
        canvasView.update(
            skin: currentSkin,
            state: renderStateForDisplay(),
            phaseMs: currentPhaseMs(),
            morph: latestMorphSnapshot
        )
    }
}

/// Root content view that forwards clicks outside the active pill/hover-trigger region straight through to apps below.
@MainActor
private final class SpeakPanelRootView: NSView {
    private unowned let canvasView: SpeakSkinCanvasView

    init(frame: NSRect, canvasView: SpeakSkinCanvasView) {
        self.canvasView = canvasView
        super.init(frame: frame)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        return nil
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        let local = convert(point, from: superview)
        let canvasPt = canvasView.convert(local, from: self)
        return canvasView.containsInteractivePoint(canvasPt) ? canvasView : nil
    }
}

@MainActor
private final class SpeakSkinCanvasView: NSView {
    private struct PillDragSession {
        let initialMouseScreen: NSPoint
        let initialWindowOrigin: NSPoint
        let allowTapOnRelease: Bool
        var didExceedThreshold: Bool = false
    }

    private let layout: SpeakSkinLayout
    private let canvasInsetX: CGFloat
    private let canvasInsetY: CGFloat
    var onCancelTap: @MainActor () -> Void = {}
    var onStatusTap: @MainActor () -> Void = {}
    var onStartDictation: @MainActor () -> Void = {}
    var onStartMeeting: @MainActor () -> Void = {}
    var onHoverChange: @MainActor (Bool) -> Void = { _ in }
    var onHoverActionChange: @MainActor (String?) -> Void = { _ in }
    var onPointerInteraction: @MainActor () -> Void = {}
    var onWindowOriginDragged: @MainActor (NSPoint) -> Void = { _ in }
    private var primitives: [SpeakDrawPrimitive] = []
    private var activeMode: SpeakPillPresentationMode = .expanded
    private var activeAnchor: SpeakPanelPosition = .bottom
    private var activeTriggerViewRect: NSRect = .zero
    private var hoverTrackingArea: NSTrackingArea?
    private var dragSession: PillDragSession?

    init(frame: NSRect, layout: SpeakSkinLayout, canvasInsetX: CGFloat, canvasInsetY: CGFloat) {
        self.layout = layout
        self.canvasInsetX = canvasInsetX
        self.canvasInsetY = canvasInsetY
        super.init(frame: frame)
        syncTriggerRectAndTrackingArea(mode: .expanded, anchor: .bottom)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        return nil
    }

    override var isFlipped: Bool { true }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    func containsInteractivePoint(_ pointInCanvasView: NSPoint) -> Bool {
        activeTriggerViewRect.contains(pointInCanvasView)
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        let local = convert(point, from: superview)
        return activeTriggerViewRect.contains(local) ? self : nil
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        reinstallHoverTrackingArea()
    }

    private func viewRect(forLayoutRect rect: LayoutRect) -> NSRect {
        NSRect(
            x: canvasInsetX + CGFloat(rect.x),
            y: canvasInsetY + CGFloat(rect.y),
            width: CGFloat(rect.width),
            height: CGFloat(rect.height)
        )
    }

    private func syncTriggerRectAndTrackingArea(mode: SpeakPillPresentationMode, anchor: SpeakPanelPosition) {
        activeMode = mode
        activeAnchor = anchor
        let trigger = layout.hoverTriggerRect(for: mode, anchor: anchor)
        let nextRect = viewRect(forLayoutRect: trigger).intersection(bounds)
        if nextRect != activeTriggerViewRect {
            activeTriggerViewRect = nextRect
            reinstallHoverTrackingArea()
        }
    }

    private func reinstallHoverTrackingArea() {
        if let existing = hoverTrackingArea {
            removeTrackingArea(existing)
        }
        let areaRect = activeTriggerViewRect.isEmpty ? bounds : activeTriggerViewRect
        var options: NSTrackingArea.Options = [.mouseEnteredAndExited, .mouseMoved, .activeAlways]
        if let window {
            let winLoc = window.convertPoint(fromScreen: NSEvent.mouseLocation)
            let viewLoc = convert(winLoc, from: nil)
            if areaRect.contains(viewLoc) {
                options.insert(.assumeInside)
            }
        }
        let area = NSTrackingArea(
            rect: areaRect,
            options: options,
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        hoverTrackingArea = area
    }

    func update(
        skin: any SpeakSkin,
        state: SpeakState,
        phaseMs: UInt64,
        morph: SpeakPillMorphSnapshot
    ) {
        syncTriggerRectAndTrackingArea(mode: morph.mode, anchor: morph.anchor)
        self.primitives = skin.renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, morph: morph)
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let ctx = NSGraphicsContext.current?.cgContext else { return }
        // Tiny sub-visible hit-catcher strictly inside the active hover trigger strip so macOS WindowServer
        // delivers hover/click events around the 76x10 bar while outside pixels stay 0-alpha click-through.
        if activeMode == .minimized || activeMode == .hoverActions, !activeTriggerViewRect.isEmpty {
            ctx.saveGState()
            ctx.setFillColor(CGColor(srgbRed: 0, green: 0, blue: 0, alpha: 4.0 / 255.0))
            ctx.fill(activeTriggerViewRect)
            ctx.restoreGState()
        }
        ctx.saveGState()
        ctx.translateBy(x: canvasInsetX, y: canvasInsetY)
        SpeakOffscreenRenderer.draw(primitives: primitives, in: ctx)
        ctx.restoreGState()
    }

    override func mouseEntered(with event: NSEvent) {
        onHoverChange(true)
        updateHoveredAction(for: event)
    }

    override func mouseMoved(with event: NSEvent) {
        if activeMode == .minimized {
            onHoverChange(true)
        } else {
            onPointerInteraction()
        }
        updateHoveredAction(for: event)
    }

    override func mouseExited(with event: NSEvent) {
        onHoverActionChange(nil)
        onHoverChange(false)
    }

    private func canvasPoint(for event: NSEvent) -> NSPoint {
        let pt = convert(event.locationInWindow, from: nil)
        return NSPoint(x: pt.x - canvasInsetX, y: pt.y - canvasInsetY)
    }

    private func updateHoveredAction(for event: NSEvent) {
        guard activeMode == .hoverActions else {
            onHoverActionChange(nil)
            return
        }
        let pt = canvasPoint(for: event)
        let hit = layout.hitTest(x: Double(pt.x), y: Double(pt.y), mode: .hoverActions, anchor: activeAnchor)
        if hit?.id == SpeakSkinLayout.hoverDictateButtonID || hit?.id == SpeakSkinLayout.hoverMeetingButtonID {
            onHoverActionChange(hit?.id)
        } else {
            onHoverActionChange(nil)
        }
    }

    override func mouseDown(with event: NSEvent) {
        let pt = canvasPoint(for: event)
        guard let hit = layout.hitTest(x: Double(pt.x), y: Double(pt.y), mode: activeMode, anchor: activeAnchor) else {
            dragSession = nil
            return
        }
        switch hit.id {
        case SpeakSkinLayout.hoverDictateButtonID:
            dragSession = nil
            onStartDictation()
        case SpeakSkinLayout.hoverMeetingButtonID:
            dragSession = nil
            onStartMeeting()
        case "cancel_button":
            dragSession = nil
            onCancelTap()
        case "status_badge":
            dragSession = nil
            onStatusTap()
        case "pill_container":
            if let window {
                let mouseScreen = window.convertPoint(toScreen: event.locationInWindow)
                dragSession = PillDragSession(
                    initialMouseScreen: mouseScreen,
                    initialWindowOrigin: window.frame.origin,
                    allowTapOnRelease: activeMode != .hoverActions
                )
            } else {
                dragSession = nil
                if activeMode != .hoverActions {
                    onStatusTap()
                }
            }
        default:
            dragSession = nil
        }
        onPointerInteraction()
    }

    override func mouseDragged(with event: NSEvent) {
        guard var session = dragSession, let window else { return }
        onPointerInteraction()
        let currentScreen = window.convertPoint(toScreen: event.locationInWindow)
        if !session.didExceedThreshold {
            guard SpeakPanelHost.exceedsDragThreshold(from: session.initialMouseScreen, to: currentScreen) else {
                return
            }
            session.didExceedThreshold = true
            dragSession = session
        }
        let dx = currentScreen.x - session.initialMouseScreen.x
        let dy = currentScreen.y - session.initialMouseScreen.y
        let nextOrigin = NSPoint(
            x: (session.initialWindowOrigin.x + dx).rounded(),
            y: (session.initialWindowOrigin.y + dy).rounded()
        )
        window.setFrameOrigin(nextOrigin)
        onWindowOriginDragged(nextOrigin)
    }

    override func mouseUp(with event: NSEvent) {
        guard let session = dragSession else { return }
        onPointerInteraction()
        dragSession = nil
        if !session.didExceedThreshold && session.allowTapOnRelease {
            onStatusTap()
        }
    }
}

/// Action emitted by `LiveHotkeyStateMachine` for global/local keyboard dictation and meeting triggers.
public enum LiveHotkeyAction: Sendable, Equatable {
    case none
    case startDictation(trigger: String)
    case stopDictation
    case cancelDictation
    case toggleMeeting(trigger: String)
}

/// Decision emitted for a `keyDown` event, pairing the controller action with whether `CGEventTap` must swallow the event.
public struct LiveHotkeyDecision: Sendable, Equatable {
    public let action: LiveHotkeyAction
    public let shouldConsume: Bool

    public init(action: LiveHotkeyAction, shouldConsume: Bool) {
        self.action = action
        self.shouldConsume = shouldConsume
    }
}

/// Pure, testable push-to-talk (`Fn` hold), double-tap `Fn` / `⌘⇧D` hands-free toggle, triple-tap `Fn` meeting toggle, and `Esc` cancel state machine.
public struct LiveHotkeyStateMachine: Sendable, Equatable {
    public static let fnKeyCode: UInt16 = 63
    /// `D`: ⌘⇧D toggles dictation. ⌘O belongs to OwO Macros, so Speak never touches it.
    public static let dictationKeyCode: UInt16 = 2
    public static let escKeyCode: UInt16 = 53
    public static let defaultMinHoldDurationMs: UInt64 = 180
    public static let defaultDoubleTapWindowMs: UInt64 = 350
    private static let relevantModifiers: NSEvent.ModifierFlags = [.function, .option, .command, .control, .shift]

    private enum Mode: Sendable, Equatable {
        case idle
        case holdFn(pressedAtMs: UInt64)
        case pendingFnDoubleTap(releasedAtMs: UInt64)
        case dictationChordToggle(
            startedAtMs: UInt64?,
            lockedHandsFree: Bool,
            fnSecondTapPressedAtMs: UInt64? = nil,
            fnSecondTapReleasedAtMs: UInt64? = nil
        )
        case meetingActive(fnTapCount: Int, fnPressedAtMs: UInt64?, lastTapReleasedAtMs: UInt64?)
    }

    public let minHoldDurationMs: UInt64
    public let doubleTapWindowMs: UInt64
    private var mode: Mode = .idle

    public init(
        minHoldDurationMs: UInt64 = LiveHotkeyStateMachine.defaultMinHoldDurationMs,
        doubleTapWindowMs: UInt64 = LiveHotkeyStateMachine.defaultDoubleTapWindowMs
    ) {
        self.minHoldDurationMs = minHoldDurationMs
        self.doubleTapWindowMs = doubleTapWindowMs
    }

    public var isLockedHandsFree: Bool {
        if case .dictationChordToggle(_, let locked, _, _) = mode {
            return locked
        }
        return false
    }

    public var isPendingFnDoubleTap: Bool {
        if case .pendingFnDoubleTap = mode {
            return true
        }
        return false
    }

    public var isMeetingActive: Bool {
        if case .meetingActive = mode {
            return true
        }
        return false
    }

    public func pendingFnDoubleTapRemainingMs(nowMs: UInt64) -> UInt64? {
        guard case .pendingFnDoubleTap(let releasedAtMs) = mode else {
            return nil
        }
        if nowMs < releasedAtMs {
            return doubleTapWindowMs
        }
        let elapsedMs = nowMs - releasedAtMs
        return elapsedMs >= doubleTapWindowMs ? 0 : (doubleTapWindowMs - elapsedMs)
    }

    /// Maps `CGEventFlags` onto the `NSEvent.ModifierFlags` bits evaluated by `LiveHotkeyStateMachine`.
    public static func modifierFlags(from cgFlags: CGEventFlags) -> NSEvent.ModifierFlags {
        var flags: NSEvent.ModifierFlags = []
        if cgFlags.contains(.maskCommand) { flags.insert(.command) }
        if cgFlags.contains(.maskShift) { flags.insert(.shift) }
        if cgFlags.contains(.maskAlternate) { flags.insert(.option) }
        if cgFlags.contains(.maskControl) { flags.insert(.control) }
        if cgFlags.contains(.maskSecondaryFn) { flags.insert(.function) }
        return flags
    }

    public mutating func reset() {
        mode = .idle
    }

    public mutating func syncExternalState(isListening: Bool, isMeetingActive: Bool = false) {
        if isMeetingActive {
            if case .meetingActive = mode {
                return
            }
            mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            return
        }
        if isListening {
            switch mode {
            case .idle, .meetingActive:
                mode = .dictationChordToggle(startedAtMs: nil, lockedHandsFree: true)
            case .holdFn, .pendingFnDoubleTap, .dictationChordToggle:
                break
            }
        } else {
            mode = .idle
        }
    }

    public mutating func handlePendingFnDoubleTapTimeout(nowMs: UInt64) -> LiveHotkeyAction {
        guard case .pendingFnDoubleTap(let releasedAtMs) = mode else {
            return .none
        }
        guard nowMs >= releasedAtMs, (nowMs - releasedAtMs) >= doubleTapWindowMs else {
            return .none
        }
        mode = .idle
        return .cancelDictation
    }

    public mutating func handleFlagsChanged(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        nowMs: UInt64
    ) -> LiveHotkeyAction {
        let masked = modifiers.intersection(Self.relevantModifiers)
        // Check `.function` release before keyCode so overlapping modifier events never wedge hold or tap tracking.
        if !masked.contains(.function) {
            switch mode {
            case .holdFn(let pressedAtMs):
                let heldMs = nowMs >= pressedAtMs ? (nowMs - pressedAtMs) : 0
                if heldMs < minHoldDurationMs {
                    guard doubleTapWindowMs > 0 else {
                        mode = .idle
                        return .cancelDictation
                    }
                    // Keep listening active across the double-tap window so a 2nd Fn press locks hands-free without bouncing.
                    mode = .pendingFnDoubleTap(releasedAtMs: nowMs)
                    return .none
                }
                mode = .idle
                return .stopDictation
            case .dictationChordToggle(let startedAtMs, let lockedHandsFree, let secondTapPressedAtMs?, _):
                let heldMs = nowMs >= secondTapPressedAtMs ? (nowMs - secondTapPressedAtMs) : 0
                let secondTapReleasedAtMs: UInt64? =
                    (masked.isEmpty && heldMs < minHoldDurationMs && doubleTapWindowMs > 0) ? nowMs : nil
                mode = .dictationChordToggle(
                    startedAtMs: startedAtMs,
                    lockedHandsFree: lockedHandsFree,
                    fnSecondTapPressedAtMs: nil,
                    fnSecondTapReleasedAtMs: secondTapReleasedAtMs
                )
                return .none
            case .meetingActive(let tapCount, let pressedAtMs?, _):
                let heldMs = nowMs >= pressedAtMs ? (nowMs - pressedAtMs) : 0
                if masked.isEmpty && heldMs < minHoldDurationMs && doubleTapWindowMs > 0 {
                    let nextCount = tapCount + 1
                    if nextCount >= 3 {
                        mode = .idle
                        return .toggleMeeting(trigger: "hotkey:fn_triple")
                    }
                    mode = .meetingActive(
                        fnTapCount: nextCount,
                        fnPressedAtMs: nil,
                        lastTapReleasedAtMs: nowMs
                    )
                } else {
                    mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
                }
                return .none
            case .idle, .pendingFnDoubleTap, .dictationChordToggle, .meetingActive:
                break
            }
        }
        if !masked.isEmpty && masked != .function {
            switch mode {
            case .meetingActive:
                mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _):
                mode = .dictationChordToggle(startedAtMs: startedAtMs, lockedHandsFree: lockedHandsFree)
            case .idle, .holdFn, .pendingFnDoubleTap:
                break
            }
            return .none
        }
        guard keyCode == Self.fnKeyCode else { return .none }
        if masked == .function {
            switch mode {
            case .idle:
                mode = .holdFn(pressedAtMs: nowMs)
                return .startDictation(trigger: "hotkey:fn_hold")
            case .pendingFnDoubleTap(let releasedAtMs):
                if nowMs >= releasedAtMs, (nowMs - releasedAtMs) <= doubleTapWindowMs {
                    mode = .dictationChordToggle(
                        startedAtMs: nowMs,
                        lockedHandsFree: true,
                        fnSecondTapPressedAtMs: nowMs,
                        fnSecondTapReleasedAtMs: nil
                    )
                    return .none
                }
                mode = .holdFn(pressedAtMs: nowMs)
                return .none
            case .dictationChordToggle(_, let lockedHandsFree, let secondTapPressedAtMs, let secondTapReleasedAtMs)
                where lockedHandsFree:
                guard secondTapPressedAtMs == nil else { return .none }
                if let releasedAtMs = secondTapReleasedAtMs,
                   nowMs >= releasedAtMs,
                   (nowMs - releasedAtMs) <= doubleTapWindowMs
                {
                    mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
                    return .toggleMeeting(trigger: "hotkey:fn_triple")
                }
                mode = .idle
                return .stopDictation
            case .meetingActive(let tapCount, let pressedAtMs, let lastTapReleasedAtMs):
                guard pressedAtMs == nil else { return .none }
                let validCount: Int
                if tapCount > 0,
                   let lastRelease = lastTapReleasedAtMs,
                   nowMs >= lastRelease,
                   (nowMs - lastRelease) <= doubleTapWindowMs
                {
                    validCount = tapCount
                } else {
                    validCount = 0
                }
                mode = .meetingActive(fnTapCount: validCount, fnPressedAtMs: nowMs, lastTapReleasedAtMs: nil)
                return .none
            case .holdFn, .dictationChordToggle:
                return .none
            }
        }
        return .none
    }

    public mutating func evaluateKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool,
        nowMs: UInt64
    ) -> LiveHotkeyDecision {
        // Active meetings pass Esc, Cmd+Shift+D, and all other keys through without interrupting the recording.
        if case .meetingActive = mode {
            mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }

        let masked = modifiers.intersection(Self.relevantModifiers)

        // Esc cancels active dictation without pasting (only intercepted while listening).
        if keyCode == Self.escKeyCode && masked.isEmpty {
            guard mode != .idle else {
                return LiveHotkeyDecision(action: .none, shouldConsume: false)
            }
            if isRepeat {
                return LiveHotkeyDecision(action: .none, shouldConsume: true)
            }
            mode = .idle
            return LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        }

        // Strict ⌘⇧D interception: plain 'd' and every other D chord (⌘D, ⌘⌥⇧D, etc.) always pass through.
        let isHoldingFn: Bool
        if case .holdFn = mode { isHoldingFn = true } else { isHoldingFn = false }
        let dictationModifiers: NSEvent.ModifierFlags = [.command, .shift]
        let isDictationChord = (keyCode == Self.dictationKeyCode)
            && (masked == dictationModifiers || (isHoldingFn && masked == dictationModifiers.union(.function)))
        guard isDictationChord else {
            if case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _) = mode {
                mode = .dictationChordToggle(startedAtMs: startedAtMs, lockedHandsFree: lockedHandsFree)
            }
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }

        // Always swallow ⌘⇧D (including repeats and double-tap lock) so the focused app never sees it.
        guard !isRepeat else {
            return LiveHotkeyDecision(action: .none, shouldConsume: true)
        }

        switch mode {
        case .idle:
            mode = .dictationChordToggle(startedAtMs: nowMs, lockedHandsFree: false)
            return LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        case .holdFn, .pendingFnDoubleTap:
            // Promote to hands-free locked toggle so releasing Fn or pending timeout does not cut off dictation.
            mode = .dictationChordToggle(startedAtMs: nowMs, lockedHandsFree: true)
            return LiveHotkeyDecision(action: .none, shouldConsume: true)
        case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _):
            // 2nd ⌘⇧D (or 2nd D while holding ⌘⇧) within doubleTapWindowMs locks hands-free instead of immediately stopping.
            if !lockedHandsFree,
               let startMs = startedAtMs,
               nowMs >= startMs,
               (nowMs - startMs) <= doubleTapWindowMs
            {
                mode = .dictationChordToggle(startedAtMs: startMs, lockedHandsFree: true)
                return LiveHotkeyDecision(action: .none, shouldConsume: true)
            }
            mode = .idle
            return LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        case .meetingActive:
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }
    }

    public mutating func handleKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool,
        nowMs: UInt64 = 0
    ) -> LiveHotkeyAction {
        evaluateKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat, nowMs: nowMs).action
    }
}

/// Active global hotkey monitor backed by `CGEventTap` (swallowing `⌘⇧D` and active `Esc` before focused apps see them),
/// with automatic graceful fallback to `NSEvent` global/local monitors when `CGEventTap` cannot be created.
@MainActor
public final class LiveHotkeyMonitor {
    private final class TapCallbackBox {
        weak var monitor: LiveHotkeyMonitor?
        var tapPort: CFMachPort?

        init(monitor: LiveHotkeyMonitor) {
            self.monitor = monitor
        }
    }

    private var machine = LiveHotkeyStateMachine()
    private var pendingStarts = 0
    private var pendingMeetingToggles = 0
    private var clock: (any SpeakClock)?
    private var onAction: (@MainActor (LiveHotkeyAction) -> Void)?
    private let timerFactory: DoneAutoResetScheduler.TimerFactory
    private var pendingFnDoubleTapGeneration: UInt64 = 0
    private var cancelPendingFnDoubleTap: (@MainActor () -> Void)?

    private var tapPort: CFMachPort?
    private var runLoopSource: CFRunLoopSource?
    private var retainedBox: Unmanaged<TapCallbackBox>?

    private var globalMonitor: Any?
    private var localMonitor: Any?
    private var hasFallbackInstalled = false
    private let trustChecker: @MainActor () -> Bool
    private let customTapInstaller: (@MainActor () -> Bool)?
    private let customFallbackInstaller: (@MainActor () -> Void)?
    private let customFallbackTeardown: (@MainActor () -> Void)?

    public private(set) var isUsingEventTap = false
    public private(set) var isStarted = false
    public var isPendingFnDoubleTap: Bool { machine.isPendingFnDoubleTap }
    public var isLockedHandsFree: Bool { machine.isLockedHandsFree }
    public var isMeetingActive: Bool { machine.isMeetingActive }
    public var hasPendingFnDoubleTapTimer: Bool { cancelPendingFnDoubleTap != nil }

    public init(
        trustChecker: @escaping @MainActor () -> Bool = { AXIsProcessTrusted() },
        eventTapInstaller: (@MainActor () -> Bool)? = nil,
        fallbackInstaller: (@MainActor () -> Void)? = nil,
        fallbackTeardown: (@MainActor () -> Void)? = nil,
        timerFactory: @escaping DoneAutoResetScheduler.TimerFactory = DoneAutoResetScheduler.defaultTimerFactory
    ) {
        self.trustChecker = trustChecker
        self.customTapInstaller = eventTapInstaller
        self.customFallbackInstaller = fallbackInstaller
        self.customFallbackTeardown = fallbackTeardown
        self.timerFactory = timerFactory
    }

    public func syncState(_ state: SpeakState, isMeetingActive: Bool = false) {
        guard pendingMeetingToggles == 0 else { return }
        if isMeetingActive {
            machine.syncExternalState(isListening: state.isListening, isMeetingActive: true)
            cancelPendingFnDoubleTapTimer()
            return
        }
        switch state {
        case .listening:
            machine.syncExternalState(isListening: true, isMeetingActive: false)
        case .idle, .transcribing, .done, .error:
            if pendingStarts == 0 {
                machine.syncExternalState(isListening: false, isMeetingActive: false)
                cancelPendingFnDoubleTapTimer()
            }
        }
    }

    public func beginStart() {
        pendingStarts += 1
    }

    public func finishStart(isListening: Bool) {
        pendingStarts = max(0, pendingStarts - 1)
        if !isListening && pendingStarts == 0 && pendingMeetingToggles == 0 {
            machine.syncExternalState(isListening: false)
            cancelPendingFnDoubleTapTimer()
        }
    }

    public func beginMeetingToggle() {
        pendingMeetingToggles += 1
    }

    public func finishMeetingToggle(isListening: Bool, isMeetingActive: Bool) {
        pendingMeetingToggles = max(0, pendingMeetingToggles - 1)
        if pendingMeetingToggles == 0 {
            machine.syncExternalState(isListening: isListening, isMeetingActive: isMeetingActive)
            if !isListening || isMeetingActive {
                cancelPendingFnDoubleTapTimer()
            }
        }
    }

    @discardableResult
    public func start(
        clock: any SpeakClock,
        onAction: @escaping @MainActor (LiveHotkeyAction) -> Void,
        onFallbackWarning: ((String) -> Void)? = nil
    ) -> Bool {
        stop()
        self.clock = clock
        self.onAction = onAction
        self.isStarted = true

        let installed = customTapInstaller?() ?? installCGEventTap()
        if installed {
            isUsingEventTap = true
            return true
        }

        isUsingEventTap = false
        onFallbackWarning?(
            "Warning: CGEventTap unavailable (grant Accessibility permission to swallow ⌘⇧D); falling back to NSEvent monitor."
        )
        if let customFallbackInstaller {
            customFallbackInstaller()
        } else {
            installNSEventFallbackMonitors()
        }
        hasFallbackInstalled = true
        return false
    }

    /// Live-upgrades an active `NSEvent` fallback monitor to `CGEventTap` once Accessibility trust is granted,
    /// without dropping `clock`, `onAction`, or `LiveHotkeyStateMachine` state.
    @discardableResult
    public func upgradeToEventTapIfTrusted() -> Bool {
        guard isStarted, !isUsingEventTap, trustChecker() else {
            return false
        }
        let installed = customTapInstaller?() ?? installCGEventTap()
        guard installed else {
            return false
        }
        teardownNSEventFallbackMonitors()
        isUsingEventTap = true
        return true
    }

    private func teardownNSEventFallbackMonitors() {
        if hasFallbackInstalled {
            hasFallbackInstalled = false
            customFallbackTeardown?()
        }
        if let token = globalMonitor {
            NSEvent.removeMonitor(token)
            globalMonitor = nil
        }
        if let token = localMonitor {
            NSEvent.removeMonitor(token)
            localMonitor = nil
        }
    }

    public func stop() {
        cancelPendingFnDoubleTapTimer()
        pendingStarts = 0
        pendingMeetingToggles = 0
        machine.reset()
        if let port = tapPort {
            CGEvent.tapEnable(tap: port, enable: false)
            CFMachPortInvalidate(port)
            tapPort = nil
        }
        if let source = runLoopSource {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes)
            runLoopSource = nil
        }
        if let boxRef = retainedBox {
            retainedBox = nil
            boxRef.release()
        }
        teardownNSEventFallbackMonitors()
        isUsingEventTap = false
        isStarted = false
        onAction = nil
        clock = nil
    }

    private func installCGEventTap() -> Bool {
        let box = TapCallbackBox(monitor: self)
        let retained = Unmanaged.passRetained(box)
        let mask: CGEventMask = (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.flagsChanged.rawValue)

        let callback: CGEventTapCallBack = { _, type, event, refcon in
            guard let refcon else { return Unmanaged.passUnretained(event) }
            let box = Unmanaged<TapCallbackBox>.fromOpaque(refcon).takeUnretainedValue()
            if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                if let port = box.tapPort {
                    CGEvent.tapEnable(tap: port, enable: true)
                }
                return Unmanaged.passUnretained(event)
            }
            let rawKeyCode = event.getIntegerValueField(.keyboardEventKeycode)
            guard rawKeyCode >= 0, rawKeyCode <= Int64(UInt16.max) else {
                return Unmanaged.passUnretained(event)
            }
            let keyCode = UInt16(rawKeyCode)
            let modifiers = LiveHotkeyStateMachine.modifierFlags(from: event.flags)
            let isRepeat = (type == .keyDown) ? (event.getIntegerValueField(.keyboardEventAutorepeat) != 0) : false

            let shouldConsume = MainActor.assumeIsolated { () -> Bool in
                guard let monitor = box.monitor else { return false }
                return monitor.handleCGEvent(type: type, keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat)
            }
            return shouldConsume ? nil : Unmanaged.passUnretained(event)
        }

        // `.defaultTap` is required so returning `nil` swallows ⌘⇧D before focused apps see it.
        guard let port = CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .defaultTap,
            eventsOfInterest: mask,
            callback: callback,
            userInfo: retained.toOpaque()
        ) else {
            retained.release()
            return false
        }

        guard let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, port, 0) else {
            CFMachPortInvalidate(port)
            retained.release()
            return false
        }

        box.tapPort = port
        self.tapPort = port
        self.runLoopSource = source
        self.retainedBox = retained

        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: port, enable: true)
        return true
    }

    private func handleCGEvent(
        type: CGEventType,
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool
    ) -> Bool {
        switch type {
        case .flagsChanged:
            return handleFlagsChanged(keyCode: keyCode, modifiers: modifiers)
        case .keyDown:
            return handleKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat)
        default:
            return false
        }
    }

    private func installNSEventFallbackMonitors() {
        globalMonitor = NSEvent.addGlobalMonitorForEvents(matching: [.flagsChanged, .keyDown]) { [weak self] event in
            let type = event.type
            let keyCode = event.keyCode
            let flags = event.modifierFlags
            let isRepeat = (type == .keyDown) ? event.isARepeat : false
            MainActor.assumeIsolated {
                _ = self?.handleNSEvent(type: type, keyCode: keyCode, modifiers: flags, isRepeat: isRepeat)
            }
        }
        localMonitor = NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged, .keyDown]) { [weak self] event in
            let type = event.type
            let keyCode = event.keyCode
            let flags = event.modifierFlags
            let isRepeat = (type == .keyDown) ? event.isARepeat : false
            let consume = MainActor.assumeIsolated { () -> Bool in
                self?.handleNSEvent(type: type, keyCode: keyCode, modifiers: flags, isRepeat: isRepeat) ?? false
            }
            return consume ? nil : event
        }
    }

    private func handleNSEvent(
        type: NSEvent.EventType,
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool
    ) -> Bool {
        switch type {
        case .flagsChanged:
            return handleFlagsChanged(keyCode: keyCode, modifiers: modifiers)
        case .keyDown:
            return handleKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat)
        default:
            return false
        }
    }

    /// Deterministic flags-changed entry point (reused by `CGEventTap`, `NSEvent` fallback, and unit tests).
    @discardableResult
    public func handleFlagsChanged(keyCode: UInt16, modifiers: NSEvent.ModifierFlags) -> Bool {
        guard let clock, let onAction else { return false }
        let wasPending = machine.isPendingFnDoubleTap
        let action = machine.handleFlagsChanged(keyCode: keyCode, modifiers: modifiers, nowMs: clock.nowMs())
        let isPending = machine.isPendingFnDoubleTap
        if !wasPending && isPending {
            schedulePendingFnDoubleTapTimer(delayMs: machine.doubleTapWindowMs)
        } else if wasPending && !isPending {
            cancelPendingFnDoubleTapTimer()
        }
        if action != .none {
            onAction(action)
        }
        return false
    }

    /// Deterministic key-down entry point (reused by `CGEventTap`, `NSEvent` fallback, and unit tests).
    @discardableResult
    public func handleKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool = false
    ) -> Bool {
        guard let clock, let onAction else { return false }
        let wasPending = machine.isPendingFnDoubleTap
        let decision = machine.evaluateKeyDown(
            keyCode: keyCode,
            modifiers: modifiers,
            isRepeat: isRepeat,
            nowMs: clock.nowMs()
        )
        if wasPending && !machine.isPendingFnDoubleTap {
            cancelPendingFnDoubleTapTimer()
        }
        if decision.action != .none {
            onAction(decision.action)
        }
        return decision.shouldConsume
    }

    private func schedulePendingFnDoubleTapTimer(delayMs: UInt64) {
        cancelPendingFnDoubleTapTimer()
        let expectedGeneration = pendingFnDoubleTapGeneration
        let delaySeconds = TimeInterval(delayMs) / 1_000.0
        let cancel = timerFactory(delaySeconds) { [weak self] in
            self?.handlePendingFnDoubleTapTimerFired(expectedGeneration: expectedGeneration)
        }
        if pendingFnDoubleTapGeneration == expectedGeneration {
            cancelPendingFnDoubleTap = cancel
        } else {
            cancel()
        }
    }

    private func cancelPendingFnDoubleTapTimer() {
        pendingFnDoubleTapGeneration &+= 1
        let pending = cancelPendingFnDoubleTap
        cancelPendingFnDoubleTap = nil
        pending?()
    }

    private func handlePendingFnDoubleTapTimerFired(expectedGeneration: UInt64) {
        guard pendingFnDoubleTapGeneration == expectedGeneration else { return }
        pendingFnDoubleTapGeneration &+= 1
        cancelPendingFnDoubleTap = nil
        guard let clock, let onAction else { return }
        let nowMs = clock.nowMs()
        let action = machine.handlePendingFnDoubleTapTimeout(nowMs: nowMs)
        if action != .none {
            onAction(action)
            return
        }
        if let remainingMs = machine.pendingFnDoubleTapRemainingMs(nowMs: nowMs), remainingMs > 0 {
            // Reschedule if the dispatch timer fired slightly early relative to `clock.nowMs()`.
            schedulePendingFnDoubleTapTimer(delayMs: remainingMs)
        }
    }
}

/// Schedules an automatic `.done` -> `.idle` (~1.8s) or `.error` -> `.idle` (~5.0s) pill reset,
/// cancelling any pending timer whenever a newer state arrives.
@MainActor
public final class DoneAutoResetScheduler {
    public typealias TimerFactory = @MainActor (_ delay: TimeInterval, _ action: @escaping @MainActor () -> Void) -> @MainActor () -> Void

    private let delaySeconds: TimeInterval
    private let errorDelaySeconds: TimeInterval
    private let scheduleTimer: TimerFactory
    private var generation: UInt64 = 0
    private var cancelPending: (@MainActor () -> Void)?

    public init(
        delaySeconds: TimeInterval = 1.8,
        errorDelaySeconds: TimeInterval = 5.0,
        scheduleTimer: @escaping TimerFactory = DoneAutoResetScheduler.defaultTimerFactory
    ) {
        self.delaySeconds = delaySeconds
        self.errorDelaySeconds = errorDelaySeconds
        self.scheduleTimer = scheduleTimer
    }

    public var hasPendingReset: Bool {
        cancelPending != nil
    }

    public func handleStateChange(_ state: SpeakState, onReset: @escaping @MainActor () -> Void) {
        cancel()
        let resetDelay: TimeInterval
        switch state {
        case .done:
            resetDelay = delaySeconds
        case .error:
            resetDelay = errorDelaySeconds
        case .idle, .listening, .transcribing:
            return
        }
        generation &+= 1
        let expectedGeneration = generation
        cancelPending = scheduleTimer(resetDelay) { [weak self] in
            guard let self, self.generation == expectedGeneration else { return }
            self.cancelPending = nil
            onReset()
        }
    }

    public func cancel() {
        generation &+= 1
        let pending = cancelPending
        cancelPending = nil
        pending?()
    }

    public static func defaultTimerFactory(
        delay: TimeInterval,
        action: @escaping @MainActor () -> Void
    ) -> @MainActor () -> Void {
        let item = DispatchWorkItem {
            MainActor.assumeIsolated {
                action()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
        return {
            item.cancel()
        }
    }
}

/// Non-isolated dispatch, timer, thread, and callback-bridge helpers so `@MainActor` UI setup
/// never forms `@MainActor`-isolated closures that execute on background queues under Swift 6.
public enum SpeakDetachedDispatch {
    public static func async(
        on queue: DispatchQueue,
        _ work: @escaping @Sendable () -> Void
    ) {
        queue.async(execute: work)
    }

    public static func makeRepeatingTimer(
        on queue: DispatchQueue,
        intervalMs: Int,
        handler: @escaping @Sendable () -> Void
    ) -> DispatchSourceTimer {
        let clampedMs = max(1, intervalMs)
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(clampedMs), repeating: .milliseconds(clampedMs))
        timer.setEventHandler(handler: handler)
        timer.resume()
        return timer
    }

    @discardableResult
    public static func startThread(
        name: String,
        _ work: @escaping @Sendable () -> Void
    ) -> Thread {
        let thread = Thread {
            work()
        }
        thread.name = name
        thread.start()
        return thread
    }

    public static func makeMainRepeatingTimer(
        intervalMs: Int,
        handler: @escaping @MainActor @Sendable () -> Void
    ) -> DispatchSourceTimer {
        let clampedMs = max(1, intervalMs)
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + .milliseconds(clampedMs), repeating: .milliseconds(clampedMs))
        timer.setEventHandler {
            MainActor.assumeIsolated {
                handler()
            }
        }
        timer.resume()
        return timer
    }

    public static func bridgeToMainActor(
        _ onMain: @escaping @MainActor @Sendable () -> Void
    ) -> @Sendable () -> Void {
        {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain()
                }
            }
        }
    }

    public static func bridgeToMainActor<T>(
        _ onMain: @escaping @MainActor @Sendable () -> Void
    ) -> @Sendable (T) -> Void {
        { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain()
                }
            }
        }
    }

    public static func bridgeToMainActorValue<T: Sendable>(
        _ onMain: @escaping @MainActor @Sendable (T) -> Void
    ) -> @Sendable (T) -> Void {
        { value in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain(value)
                }
            }
        }
    }
}
