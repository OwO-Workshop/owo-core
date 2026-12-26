import CoreVideo
import Foundation
import OwoSpeakCore

/// Shared identifiers and CoreMediaIO custom property FourCCs for the OwO Speak Virtual Camera bridge.
public enum CameraBridgeConstants {
    public static let virtualDeviceUID = "dev.owo-workshop.owo-speak.camera-device"
    public static let virtualDeviceName = "OwO Speak Camera"
    public static let extensionBundleIdentifier = "dev.owo-workshop.owo-speak.camera-extension"
    /// Custom CMIO device property `'owoc'` (subscriber count integer).
    public static let subscriberCountFourCC: UInt32 = 0x6F776F63
    /// Custom CMIO device property `'owos'` (validated `<= 512 B` UTF-8 JSON overlay state).
    public static let overlayStateFourCC: UInt32 = 0x6F776F73
}

public enum CameraBridgeError: Error, Sendable, Equatable, CustomStringConvertible {
    case noPhysicalCameraAvailable
    case cameraPermissionDenied
    case captureSetupFailed(String)
    case virtualDeviceUnavailable
    case cmioOperationFailed(String, OSStatus)

    public var description: String {
        switch self {
        case .noPhysicalCameraAvailable:
            return "no physical camera available after excluding virtual camera device"
        case .cameraPermissionDenied:
            return "camera permission denied"
        case .captureSetupFailed(let detail):
            return "camera capture setup failed: \(detail)"
        case .virtualDeviceUnavailable:
            return "OwO Speak Camera virtual device is not currently active"
        case .cmioOperationFailed(let op, let status):
            return "CoreMediaIO \(op) failed (OSStatus \(status))"
        }
    }
}

/// Pure descriptor for physical camera selection and self-device feedback-loop prevention.
public struct CameraCaptureDeviceDescriptor: Sendable, Equatable, Hashable {
    public let uniqueID: String
    public let localizedName: String

    public init(uniqueID: String, localizedName: String) {
        self.uniqueID = uniqueID
        self.localizedName = localizedName
    }
}

/// Abstracted camera capture backend (`AVCaptureSession` in live app, mock in tests).
public protocol CameraCaptureBackend: AnyObject, Sendable {
    func startCapture(
        excludingDeviceUID: String,
        onFrame: @escaping @Sendable (CVPixelBuffer, UInt64) -> Void
    ) throws
    func stopCapture()
}

/// Abstracted CoreMediaIO sink + `'owos'` property backend (CMIO HAL in live app, mock in tests).
public protocol CameraCMIOSinkBackend: AnyObject, Sendable {
    func startSinkStream() throws
    func stopSinkStream()
    func enqueue(pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) throws
    func pushOverlayStateJSON(_ json: String) throws
}

/// Pure, thread-safe demand-gating controller for the OwO Speak virtual camera bridge.
///
/// Invariants:
/// - Never starts physical camera capture while idle (`subscriberCount == 0`) or overlay disabled (`!enabled`).
/// - Starts capture ONLY when `enabled && subscriberCount > 0`, always excluding `CameraBridgeConstants.virtualDeviceUID`.
/// - Stops capture immediately when `subscriberCount` drops to `0` or overlay is disabled.
/// - Pushes strictly validated `<= 512 B` `'owos'` JSON on overlay state / biome / palette changes.
public final class CameraBridgeController: @unchecked Sendable {
    private let lock = NSLock()
    private let captureBackend: any CameraCaptureBackend
    private let sinkBackend: any CameraCMIOSinkBackend
    private let onWarning: (@Sendable (String) -> Void)?
    public let compositor: CameraOverlayCompositor

    private var _overlayState: CameraOverlayState
    private var _subscriberCount: Int = 0
    private var _isCapturing: Bool = false
    private var _lastPushedStateJSON: String?
    private var _lastErrorMessage: String?

    public init(
        captureBackend: any CameraCaptureBackend,
        sinkBackend: any CameraCMIOSinkBackend,
        compositor: CameraOverlayCompositor = CameraOverlayCompositor(),
        initialState: CameraOverlayState = CameraOverlayState(),
        onWarning: (@Sendable (String) -> Void)? = nil
    ) {
        self.captureBackend = captureBackend
        self.sinkBackend = sinkBackend
        self.compositor = compositor
        self._overlayState = initialState.clamped(nativeMinimalOnly: compositor.skinGuard.isEnforced)
        self.onWarning = onWarning
    }

    public var isCapturing: Bool { lock.withLock { _isCapturing } }
    public var subscriberCount: Int { lock.withLock { _subscriberCount } }
    public var currentOverlayState: CameraOverlayState { lock.withLock { _overlayState } }
    public var lastErrorMessage: String? { lock.withLock { _lastErrorMessage } }

    /// Selects the first physical camera device while strictly excluding OwO Speak's own virtual camera.
    public static func selectPhysicalCaptureDevice(
        from devices: [CameraCaptureDeviceDescriptor],
        excludingDeviceUID: String = CameraBridgeConstants.virtualDeviceUID
    ) -> CameraCaptureDeviceDescriptor? {
        devices.first { dev in
            dev.uniqueID != excludingDeviceUID
                && dev.uniqueID != CameraBridgeConstants.virtualDeviceUID
                && dev.localizedName != CameraBridgeConstants.virtualDeviceName
        }
    }

    /// Updates the live overlay state, pushes validated `'owos'` JSON on change, and reconciles capture demand.
    public func updateOverlayState(_ state: CameraOverlayState) {
        let clamped = state.clamped(nativeMinimalOnly: compositor.skinGuard.isEnforced)
        let jsonToPush: String? = lock.withLock {
            _overlayState = clamped
            do {
                let data = try clamped.encodeValidated()
                guard let json = String(data: data, encoding: .utf8) else { return nil }
                if json == _lastPushedStateJSON { return nil }
                _lastPushedStateJSON = json
                return json
            } catch {
                _lastErrorMessage = "overlay state validation failed: \(error)"
                return nil
            }
        }

        if let jsonToPush {
            do {
                try sinkBackend.pushOverlayStateJSON(jsonToPush)
            } catch {
                recordWarning("Warning: owo-speak failed to push 'owos' state: \(error)")
            }
        }
        reconcileCapture()
    }

    /// Re-pushes the current validated `'owos'` JSON unconditionally (e.g., once the virtual CMIO device appears).
    public func republishOverlayState() {
        let jsonToPush: String? = lock.withLock {
            do {
                let data = try _overlayState.encodeValidated()
                guard let json = String(data: data, encoding: .utf8) else { return nil }
                _lastPushedStateJSON = json
                return json
            } catch {
                _lastErrorMessage = "overlay state validation failed: \(error)"
                return nil
            }
        }
        if let jsonToPush {
            do {
                try sinkBackend.pushOverlayStateJSON(jsonToPush)
            } catch {
                recordWarning("Warning: owo-speak failed to republish 'owos' state: \(error)")
            }
        }
    }

    /// Updates the virtual camera subscriber count (`'owoc'`) and starts/stops physical capture immediately.
    public func updateSubscriberCount(_ count: Int) {
        lock.withLock {
            _subscriberCount = max(0, count)
        }
        reconcileCapture()
    }

    /// Composites the active overlay onto a captured physical frame and forwards it to the CMIO sink queue.
    public func handleCapturedFrame(_ pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) {
        let state: CameraOverlayState? = lock.withLock {
            guard _isCapturing, _overlayState.enabled, _subscriberCount > 0 else { return nil }
            return _overlayState
        }
        guard let state else { return }

        _ = compositor.composite(onto: pixelBuffer, state: state)
        do {
            try sinkBackend.enqueue(pixelBuffer: pixelBuffer, presentationTimeNs: presentationTimeNs)
        } catch {
            recordWarning("Warning: owo-speak camera sink enqueue failed: \(error)")
        }
    }

    /// Immediately tears down capture and sink streaming on shutdown.
    public func shutdown() {
        let wasCapturing: Bool = lock.withLock {
            let prev = _isCapturing
            _subscriberCount = 0
            _isCapturing = false
            return prev
        }
        if wasCapturing {
            captureBackend.stopCapture()
            sinkBackend.stopSinkStream()
        }
    }

    private func reconcileCapture() {
        enum Transition { case none, start, stop }
        let transition: Transition = lock.withLock {
            let shouldCapture = _overlayState.enabled && _subscriberCount > 0
            if shouldCapture && !_isCapturing {
                _isCapturing = true
                _lastErrorMessage = nil
                return .start
            }
            if !shouldCapture && _isCapturing {
                _isCapturing = false
                return .stop
            }
            return .none
        }

        switch transition {
        case .none:
            return
        case .stop:
            captureBackend.stopCapture()
            sinkBackend.stopSinkStream()
        case .start:
            do {
                try sinkBackend.startSinkStream()
                try captureBackend.startCapture(excludingDeviceUID: CameraBridgeConstants.virtualDeviceUID) { [weak self] pb, ptsNs in
                    self?.handleCapturedFrame(pb, presentationTimeNs: ptsNs)
                }
            } catch {
                lock.withLock {
                    _isCapturing = false
                    _lastErrorMessage = "\(error)"
                }
                captureBackend.stopCapture()
                sinkBackend.stopSinkStream()
                recordWarning("Warning: owo-speak camera capture start failed: \(error)")
            }
        }
    }

    private func recordWarning(_ message: String) {
        lock.withLock {
            _lastErrorMessage = message
        }
        onWarning?(message)
    }
}
