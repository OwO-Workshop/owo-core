import Foundation
import OwoCtlSwift
import OwoMacros
import OwoMacrosUI

/// Thin production daemon adapter wiring the current `MacroDispatcher` / `MacroVault` /
/// `MacroDaemonRuntimeBridge` into `MacrosStudioControlBackend`.
///
/// Connected mutations route exclusively over `owod.sock` (`service.call` and `config.set`);
/// local closures run only in standalone mode (`isSyncedToOwod == false`).
@MainActor
enum LiveMacrosStudioBackend {
    static func make(
        dispatcher: MacroDispatcher,
        vault: MacroVault,
        socketPath: String,
        bridge: MacroDaemonRuntimeBridge,
        hidSource: HidKeypadSource
    ) -> MacrosStudioControlBackend {
        let initialSnapshot = snapshot(
            from: dispatcher,
            vault: vault,
            bridge: bridge,
            previous: MacrosStudioDaemonSnapshot(
                isSyncedToOwod: bridge.isSyncedToOwod,
                appliedConfig: bridge.latestConfig,
                vaultDisplayPath: MacrosStudioDaemonSnapshot.formatDisplayPath(vault.directoryURL.path)
            )
        )

        return MacrosStudioControlBackend(
            initialSnapshot: initialSnapshot,
            socketPath: socketPath,
            standaloneCall: { [weak dispatcher] action, arguments in
                guard let dispatcher else {
                    throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "macros dispatcher unavailable"))
                }
                return try dispatcher.handleServiceCall(action: action, arguments: arguments)
            },
            standaloneUpdateSetting: { [bridge, vault, hidSource, weak dispatcher] key, value in
                try bridge.applyLocalSetting(
                    key: key,
                    value: value,
                    vault: vault,
                    dispatcher: dispatcher,
                    hidSource: hidSource
                )
            },
            refreshProvider: { [weak dispatcher, bridge, vault] current in
                guard let dispatcher else { return current }
                return snapshot(from: dispatcher, vault: vault, bridge: bridge, previous: current)
            },
            revealVault: {
                MacrosStudioControlBackend.defaultRevealVault(at: vault.directoryURL)
            }
        )
    }

    static func snapshot(
        from dispatcher: MacroDispatcher,
        vault: MacroVault,
        bridge: MacroDaemonRuntimeBridge,
        previous: MacrosStudioDaemonSnapshot
    ) -> MacrosStudioDaemonSnapshot {
        let bindings = dispatcher.currentBindings()
        let devices = dispatcher.devicesProvider?() ?? previous.connectedDevices
        let permissions: MacroPermissionsSnapshot
        if let snap = dispatcher.permissionsSnapshotProvider?() {
            permissions = snap
        } else if let trust = dispatcher.trustStatusProvider?() {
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
        } else {
            permissions = previous.permissions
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
            isSyncedToOwod: bridge.isSyncedToOwod,
            appliedConfig: bridge.latestConfig,
            vaultDisplayPath: MacrosStudioDaemonSnapshot.formatDisplayPath(vault.directoryURL.path),
            lastKeyEventText: previous.lastKeyEventText
        )
    }
}
