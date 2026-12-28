import CoreGraphics
import Foundation
import OwoFrameCore
import ScreenCaptureKit

private final class LiveCaptureSnapshot: FrameCaptureSnapshot, @unchecked Sendable {
    let surfaces: CaptureSurfaceSnapshot
    private let content: SCShareableContent

    init(content: SCShareableContent) {
        self.content = content

        let mainDisplayID = CGMainDisplayID()
        let displays: [DisplayInfo] = content.displays.map { display in
            let frame = ScreenRect(
                x: Double(display.frame.origin.x),
                y: Double(display.frame.origin.y),
                width: Double(display.frame.size.width),
                height: Double(display.frame.size.height)
            )
            let filter = SCContentFilter(display: display, excludingWindows: [])
            let scale = max(1.0, Double(filter.pointPixelScale))
            return DisplayInfo(
                displayId: display.displayID,
                name: "Display \(display.displayID)",
                frame: frame,
                visibleFrame: frame,
                scale: scale,
                primary: display.displayID == mainDisplayID
            )
        }

        let windows: [CaptureWindowSurface] = content.windows.map { window in
            CaptureWindowSurface(
                windowId: window.windowID,
                bounds: ScreenRect(
                    x: Double(window.frame.origin.x),
                    y: Double(window.frame.origin.y),
                    width: Double(window.frame.size.width),
                    height: Double(window.frame.size.height)
                ),
                isOnScreen: window.isOnScreen,
                layer: window.windowLayer,
                hasOwner: window.owningApplication != nil
            )
        }

        self.surfaces = CaptureSurfaceSnapshot(displays: displays, windows: windows)
    }

    func captureDisplayImage(
        displayID: UInt32,
        pixelWidth: Int,
        pixelHeight: Int,
        downscaled: Bool
    ) async throws -> RawCaptureImage {
        guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
            throw FrameError.screenNotFound(displayID)
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = LiveScreenCaptureBackend.makeStreamConfiguration(
            width: pixelWidth,
            height: pixelHeight,
            downscaled: downscaled,
            ignoreShadows: false
        )
        let image = try await LiveScreenCaptureBackend.runSCKit {
            try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        }
        return RawCaptureImage(
            image: image,
            backingScale: max(1.0, Double(filter.pointPixelScale))
        )
    }

    func captureWindowImage(
        windowID: UInt32,
        maxDimension: Int?
    ) async throws -> RawCaptureImage {
        guard let window = content.windows.first(where: { $0.windowID == windowID }) else {
            throw FrameError.windowNotFound(windowID)
        }
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let scale = max(1.0, Double(filter.pointPixelScale))
        let nativeW = max(1, Int((Double(window.frame.width) * scale).rounded()))
        let nativeH = max(1, Int((Double(window.frame.height) * scale).rounded()))
        let targetSize = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: nativeW,
            nativeHeight: nativeH,
            maxDimension: maxDimension
        )
        let config = LiveScreenCaptureBackend.makeStreamConfiguration(
            width: targetSize.width,
            height: targetSize.height,
            downscaled: targetSize.width < nativeW || targetSize.height < nativeH,
            ignoreShadows: true
        )
        let image = try await LiveScreenCaptureBackend.runSCKit {
            try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        }
        return RawCaptureImage(image: image, backingScale: scale)
    }
}

/// Stateless macOS `ScreenCaptureKit` raw-pixel OS adapter (`SCShareableContent` + `SCScreenshotManager`).
///
/// Strictly lazy: only invoked by `FrameCapturePipeline` when `frame.screenshot` runs after
/// Screen Recording preflight passes. All display/window resolution, region clipping, pixel
/// cropping/downscaling, PNG encoding, clock-stamped persistence, and timeout enforcement
/// live in `FrameCapturePipeline` (`OwoFrameCore`).
public final class LiveScreenCaptureBackend: FrameCaptureBackend, Sendable {
    public init() {}

    public func openSnapshot() async throws -> any FrameCaptureSnapshot {
        let content = try await Self.runSCKit {
            try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        }
        return LiveCaptureSnapshot(content: content)
    }

    /// Maps ScreenCaptureKit `-3801` (`SCStreamError.userDeclined`, e.g., Sequoia 30-day re-auth)
    /// into typed `FrameError.screenRecordingPermissionDenied`.
    public static func mapCaptureError(_ error: Error) -> FrameError {
        if let frameErr = error as? FrameError {
            return frameErr
        }
        let nsErr = error as NSError
        if nsErr.domain == SCStreamErrorDomain && nsErr.code == SCStreamError.userDeclined.rawValue {
            return .screenRecordingPermissionDenied
        }
        return .captureFailed(nsErr.localizedDescription)
    }

    fileprivate static func runSCKit<T>(_ operation: () async throws -> T) async throws -> T {
        do {
            return try await operation()
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw mapCaptureError(error)
        }
    }

    fileprivate static func makeStreamConfiguration(
        width: Int,
        height: Int,
        downscaled: Bool,
        ignoreShadows: Bool
    ) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.captureResolution = .best
        config.scalesToFit = downscaled
        config.preservesAspectRatio = true
        config.width = max(1, width)
        config.height = max(1, height)
        if ignoreShadows {
            config.ignoreShadowsSingleWindow = true
        }
        return config
    }
}
