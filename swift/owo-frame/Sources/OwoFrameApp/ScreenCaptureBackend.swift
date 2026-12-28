import CoreGraphics
import Foundation
import OwoFrameCore
import ScreenCaptureKit

/// Thin macOS `ScreenCaptureKit` raw-pixel OS adapter (`SCShareableContent` + `SCScreenshotManager`).
///
/// Strictly lazy: only invoked by `FrameCapturePipeline` when `frame.screenshot` runs after
/// Screen Recording preflight passes. All display/window resolution, region clipping, pixel
/// cropping/downscaling, PNG encoding, clock-stamped persistence, and timeout enforcement
/// live in `FrameCapturePipeline` (`OwoFrameCore`).
public final class LiveScreenCaptureBackend: FrameCaptureBackend, @unchecked Sendable {
    private let lock = NSLock()
    private var cachedContent: SCShareableContent?

    public init() {}

    public func shareableSurfaces() async throws -> CaptureSurfaceSnapshot {
        let content = try await fetchShareableContent()
        lock.withLock { cachedContent = content }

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

        return CaptureSurfaceSnapshot(displays: displays, windows: windows)
    }

    public func captureDisplayImage(
        displayID: UInt32,
        pixelWidth: Int,
        pixelHeight: Int,
        downscaled: Bool
    ) async throws -> RawCaptureImage {
        let display = try await resolveDisplay(displayID: displayID)
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = Self.makeStreamConfiguration(
            width: pixelWidth,
            height: pixelHeight,
            downscaled: downscaled,
            ignoreShadows: false
        )
        let image = try await captureImage(filter: filter, configuration: config)
        return RawCaptureImage(
            image: image,
            backingScale: max(1.0, Double(filter.pointPixelScale))
        )
    }

    public func captureWindowImage(
        windowID: UInt32,
        pixelWidth: Int,
        pixelHeight: Int,
        downscaled: Bool
    ) async throws -> RawCaptureImage {
        let window = try await resolveWindow(windowID: windowID)
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let config = Self.makeStreamConfiguration(
            width: pixelWidth,
            height: pixelHeight,
            downscaled: downscaled,
            ignoreShadows: true
        )
        let image = try await captureImage(filter: filter, configuration: config)
        return RawCaptureImage(
            image: image,
            backingScale: max(1.0, Double(filter.pointPixelScale))
        )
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
        if nsErr.code == -3801 {
            return .screenRecordingPermissionDenied
        }
        return .captureFailed(nsErr.localizedDescription)
    }

    // MARK: - Private ScreenCaptureKit Helpers

    private func fetchShareableContent() async throws -> SCShareableContent {
        do {
            return try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw Self.mapCaptureError(error)
        }
    }

    private func resolveDisplay(displayID: UInt32) async throws -> SCDisplay {
        if let cached = lock.withLock({ cachedContent })?.displays.first(where: { $0.displayID == displayID }) {
            return cached
        }
        let fresh = try await fetchShareableContent()
        lock.withLock { cachedContent = fresh }
        guard let found = fresh.displays.first(where: { $0.displayID == displayID }) else {
            throw FrameError.screenNotFound(displayID)
        }
        return found
    }

    private func resolveWindow(windowID: UInt32) async throws -> SCWindow {
        if let cached = lock.withLock({ cachedContent })?.windows.first(where: { $0.windowID == windowID }) {
            return cached
        }
        let fresh = try await fetchShareableContent()
        lock.withLock { cachedContent = fresh }
        guard let found = fresh.windows.first(where: { $0.windowID == windowID }) else {
            throw FrameError.windowNotFound(windowID)
        }
        return found
    }

    private func captureImage(
        filter: SCContentFilter,
        configuration: SCStreamConfiguration
    ) async throws -> CGImage {
        do {
            return try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw Self.mapCaptureError(error)
        }
    }

    private static func makeStreamConfiguration(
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
