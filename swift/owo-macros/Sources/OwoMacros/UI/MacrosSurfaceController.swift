import OwoMacros

/// Single-entry `@MainActor` surface controller routing OwO Macros menu-bar actions
/// (`panel_open`, `panel_close`, `lifecycle.quit`) through `MacrosStudioBackend` (`owod` when
/// connected, local owner only when standalone; never falls back locally on connected failure).
@MainActor
public final class MacrosSurfaceController {
    public typealias ErrorHandler = @MainActor (_ action: String, _ error: Error) -> Void

    private var backend: MacrosStudioBackend?
    private let isWindowVisible: @MainActor () -> Bool
    private let onPreAttachOpenWindow: @MainActor (MacrosPanelTab?) -> Void
    private let onPreAttachToggleWindow: @MainActor () -> Void
    private let onPreAttachQuit: @MainActor () -> Void
    private let onError: ErrorHandler
    private var pendingTask: Task<Void, Never>?

    public private(set) var lastErrorMessage: String?

    public init(
        backend: MacrosStudioBackend? = nil,
        isWindowVisible: @escaping @MainActor () -> Bool = { false },
        onPreAttachOpenWindow: @escaping @MainActor (MacrosPanelTab?) -> Void = { _ in },
        onPreAttachToggleWindow: @escaping @MainActor () -> Void = {},
        onPreAttachQuit: @escaping @MainActor () -> Void = {},
        onError: @escaping ErrorHandler = { _, _ in }
    ) {
        self.backend = backend
        self.isWindowVisible = isWindowVisible
        self.onPreAttachOpenWindow = onPreAttachOpenWindow
        self.onPreAttachToggleWindow = onPreAttachToggleWindow
        self.onPreAttachQuit = onPreAttachQuit
        self.onError = onError
    }

    public func attach(backend: MacrosStudioBackend) {
        self.backend = backend
    }

    /// Routes menu-bar "Open OwO Macros" through `macros.panel_open`.
    public func handleOpenWindow(tab: MacrosPanelTab? = nil) {
        guard let backend else {
            onPreAttachOpenWindow(tab)
            return
        }
        enqueue(action: "panel_open") {
            _ = try await backend.openPanel(tab: tab)
        }
    }

    /// Routes menu-bar icon toggle through `macros.panel_close` (when visible) or `macros.panel_open`.
    /// Evaluates `isWindowVisible()` inside the serialized `@MainActor` chain so rapid double-clicks
    /// observe post-transition visibility instead of stale pre-dispatch state.
    public func handleToggleWindow() {
        guard let backend else {
            onPreAttachToggleWindow()
            return
        }
        enqueue(action: "panel_toggle") { [isWindowVisible] in
            if isWindowVisible() {
                _ = try await backend.closePanel()
            } else {
                _ = try await backend.openPanel(tab: nil)
            }
        }
    }

    /// Routes menu-bar "Quit OwO Macros" through `service.call(service_id: "macros", action: "quit")`
    /// (`lifecycle.quit`). Never falls back locally if a connected `owod` call fails or times out.
    public func handleQuit() {
        guard let backend else {
            onPreAttachQuit()
            return
        }
        enqueue(action: "quit") {
            _ = try await backend.quit()
        }
    }

    /// Awaits any in-flight surface action task (for deterministic tests).
    public func waitForPendingAction() async {
        await pendingTask?.value
    }

    private func enqueue(
        action: String,
        operation: @escaping @MainActor () async throws -> Void
    ) {
        let previous = pendingTask
        pendingTask = Task { @MainActor [weak self] in
            await previous?.value
            guard let self else { return }
            do {
                try await operation()
                self.lastErrorMessage = nil
            } catch {
                self.lastErrorMessage = "Macros \(action) failed: \(error)"
                self.onError(action, error)
            }
        }
    }
}
