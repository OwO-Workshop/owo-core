import Foundation
import OwoCtlSwift
import OwoSpeakCore

/// Single-entry surface controller routing OwO Speak Menu Bar and Studio window chrome actions
/// (`panel_open`, `panel_close`, `lifecycle.quit`) through `SpeakUIActions` (`owod` when connected,
/// local `SpeakServiceDispatcher` only when standalone; never falls back locally on connected failure).
public final class SpeakSurfaceController: @unchecked Sendable {
    public typealias ErrorHandler = @Sendable (_ action: String, _ error: any Error) -> Void

    private let actions: SpeakUIActions
    private let actionQueue: DispatchQueue
    private let isStudioVisible: @MainActor () -> Bool
    private let onError: ErrorHandler
    private let toggleLock = NSLock()
    private var pendingPanelOps = 0
    private var expectedVisible: Bool?

    public init(
        actions: SpeakUIActions,
        isStudioVisible: @escaping @MainActor () -> Bool = { false },
        onError: @escaping ErrorHandler = { _, _ in },
        queueLabel: String = "dev.owo-workshop.owo-speak.surface-controller"
    ) {
        self.actions = actions
        self.actionQueue = DispatchQueue(label: queueLabel, qos: .userInteractive)
        self.isStudioVisible = isStudioVisible
        self.onError = onError
    }

    /// Routes menu-bar "Open OwO Speak" through `speak.panel_open`.
    @MainActor
    public func handleOpenStudio(tab: SpeakPanelTab? = nil) {
        var args: [String: JSONValue] = [:]
        if let tab {
            args["tab"] = .string(tab.rawValue)
        }
        toggleLock.withLock {
            pendingPanelOps += 1
            expectedVisible = true
        }
        enqueueCall(action: "panel_open", arguments: args, isPanelOp: true)
    }

    /// Routes menu-bar icon click toggle through `speak.panel_close` (when visible) or `speak.panel_open`.
    /// Tracks pending panel transitions so rapid double-clicks toggle deterministically without reading stale window state.
    @MainActor
    public func handleToggleStudio() {
        let currentVisible = isStudioVisible()
        let nextVisible: Bool = toggleLock.withLock {
            let effectiveVisible = pendingPanelOps > 0 ? (expectedVisible ?? currentVisible) : currentVisible
            let target = !effectiveVisible
            pendingPanelOps += 1
            expectedVisible = target
            return target
        }
        enqueueCall(action: nextVisible ? "panel_open" : "panel_close", arguments: [:], isPanelOp: true)
    }

    /// Routes menu-bar "Quit OwO Speak" through `service.call(service_id: "speak", action: "quit")`
    /// (`lifecycle.quit`). When connected to `owod`, never falls back to local app termination on failure.
    @MainActor
    public func handleQuit() {
        enqueueCall(action: "quit", arguments: [:], isPanelOp: false)
    }

    /// Blocks until all queued surface-controller dispatches have finished (for deterministic tests and shutdown).
    public func waitForPendingActions() {
        actionQueue.sync {}
    }

    private func enqueueCall(action: String, arguments: [String: JSONValue], isPanelOp: Bool) {
        let actions = self.actions
        let onError = self.onError
        SpeakDetachedDispatch.async(on: actionQueue) { [weak self] in
            var failed = false
            do {
                _ = try actions.call(action, arguments)
            } catch {
                failed = true
                onError(action, error)
            }
            if isPanelOp, let self {
                self.toggleLock.withLock {
                    self.pendingPanelOps = max(0, self.pendingPanelOps - 1)
                    if failed || self.pendingPanelOps == 0 {
                        self.expectedVisible = nil
                    }
                }
            }
        }
    }
}
