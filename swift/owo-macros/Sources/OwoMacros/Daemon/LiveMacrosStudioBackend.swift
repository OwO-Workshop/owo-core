import Foundation
import OwoCtlSwift
import OwoMacros
import OwoMacrosUI

/// Thin production daemon adapter wiring `MacroDaemonSession` into `MacrosStudioControlBackend`.
///
/// Connected mutations route exclusively over `owod.sock` (`service.call` and `config.set`);
/// local closures run only in standalone mode (`isSyncedToOwod == false`).
@MainActor
enum LiveMacrosStudioBackend {
    static func make(
        dispatcher: MacroDispatcher,
        vault: MacroVault,
        socketPath: String,
        session: MacroDaemonSession,
        hidSource: HidKeypadSource
    ) -> MacrosStudioControlBackend {
        let initialSnapshot = snapshot(
            from: dispatcher,
            vault: vault,
            session: session,
            hidSource: hidSource,
            previous: MacrosStudioDaemonSnapshot()
        )

        return MacrosStudioControlBackend(
            initialSnapshot: initialSnapshot,
            socketPath: socketPath,
            standaloneCall: { [weak session] action, arguments in
                guard let session else {
                    throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "macros session unavailable"))
                }
                return try session.handleServiceCall(action: action, arguments: arguments)
            },
            standaloneUpdateSetting: { [session, hidSource] key, value in
                try session.applyLocalSetting(key: key, value: value, hidSource: hidSource)
            },
            refreshProvider: { [weak dispatcher, session, vault, hidSource] current in
                guard let dispatcher else { return current }
                return snapshot(
                    from: dispatcher,
                    vault: vault,
                    session: session,
                    hidSource: hidSource,
                    previous: current
                )
            },
            revealVault: {
                MacrosStudioControlBackend.defaultRevealVault(at: vault.directoryURL)
            }
        )
    }

    static func snapshot(
        from dispatcher: MacroDispatcher,
        vault: MacroVault,
        session: MacroDaemonSession,
        hidSource: HidKeypadSource,
        previous: MacrosStudioDaemonSnapshot
    ) -> MacrosStudioDaemonSnapshot {
        let bindings = dispatcher.currentBindings()
        let hostDevices = dispatcher.connectedDevices()
        let devices = hostDevices.isEmpty ? hidSource.connectedDevices() : hostDevices
        let permissions: MacroPermissionsSnapshot
        if let snap = dispatcher.permissionsSnapshot() {
            permissions = snap
        } else {
            let trust = dispatcher.trustStatus()
            let hasDevice = bindings.contains { $0.enabled && $0.trigger?.scope == .device }
            let existingAuto = previous.permissions.item(for: .automation)
            let existingAx = previous.permissions.item(for: .accessibility)
            permissions = MacroPermissionsSnapshot.make(
                accessibilityTrusted: trust.accessibility,
                inputMonitoringStatus: trust.inputMonitoring ? .granted : .denied,
                automationStatus: existingAuto?.status ?? .notDetermined,
                guiCapable: true,
                inputMonitoringRequired: hasDevice,
                canPromptAccessibility: existingAx?.canPrompt ?? true,
                watchingAutomation: existingAuto?.watching ?? false
            )
        }
        let captureStatus = dispatcher.captureController.status()
        return MacrosStudioDaemonSnapshot(
            bindings: bindings,
            connectedDevices: devices,
            permissions: permissions,
            isPaused: dispatcher.isPaused,
            capture: MacrosStudioCaptureSnapshot(
                isActive: captureStatus.active,
                captured: captureStatus.captured
            ),
            isSyncedToOwod: session.isSyncedToOwod,
            appliedConfig: session.latestConfig,
            vaultDisplayPath: MacrosStudioDaemonSnapshot.formatDisplayPath(vault.directoryURL.path),
            lastKeyEventText: previous.lastKeyEventText
        )
    }
}
