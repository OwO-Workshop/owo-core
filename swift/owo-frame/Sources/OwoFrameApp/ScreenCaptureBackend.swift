import CoreGraphics
import Foundation
import ImageIO
import OwoFrameCore
import ScreenCaptureKit
import UniformTypeIdentifiers

private final class SendableCaptureOutcome: @unchecked Sendable {
    private let lock = NSLock()
    private var result: Result<ScreenshotResult, Error>?

    func set(_ value: Result<ScreenshotResult, Error>) {
        lock.withLock { result = value }
    }

    func get() -> Result<ScreenshotResult, Error>? {
        lock.withLock { result }
    }
}

/// Live macOS `ScreenCaptureKit` screenshot backend (`SCScreenshotManager`).
/// Strictly lazy: only invoked when `frame.screenshot` runs after preflight trust passes.
public final class LiveScreenCaptureBackend: FrameCaptureBackend, @unchecked Sendable {
    public init() {}

    public func capture(
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        rect: ScreenRect?,
        maxDimension: Int?,
        outputDirectory: URL
    ) throws -> ScreenshotResult {
        let box = SendableCaptureOutcome()
        let semaphore = DispatchSemaphore(value: 0)

        Task.detached(priority: .userInitiated) {
            do {
                let captured = try await Self.captureAsync(
                    target: target,
                    screenID: screenID,
                    windowID: windowID,
                    rect: rect,
                    maxDimension: maxDimension,
                    outputDirectory: outputDirectory
                )
                box.set(.success(captured))
            } catch {
                box.set(.failure(Self.mapCaptureError(error)))
            }
            semaphore.signal()
        }

        semaphore.wait()
        guard let outcome = box.get() else {
            throw FrameError.captureFailed("screenshot task terminated without result")
        }
        return try outcome.get()
    }

    private static func captureAsync(
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        rect: ScreenRect?,
        maxDimension: Int?,
        outputDirectory: URL
    ) async throws -> ScreenshotResult {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)

        switch target {
        case .screen:
            return try await captureScreen(
                content: content,
                screenID: screenID,
                maxDimension: maxDimension,
                outputDirectory: outputDirectory
            )

        case .window:
            return try await captureWindow(
                content: content,
                windowID: windowID,
                maxDimension: maxDimension,
                outputDirectory: outputDirectory
            )

        case .region:
            guard let rect, rect.isFiniteAndValid else {
                throw FrameError.invalidArguments("frame.screenshot target 'region' requires a finite positive 'rect'")
            }
            return try await captureRegion(
                content: content,
                rect: rect,
                screenID: screenID,
                maxDimension: maxDimension,
                outputDirectory: outputDirectory
            )
        }
    }

    private static func captureScreen(
        content: SCShareableContent,
        screenID: UInt32?,
        maxDimension: Int?,
        outputDirectory: URL
    ) async throws -> ScreenshotResult {
        let display = try selectDisplay(from: content.displays, screenID: screenID)
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let scale = max(1.0, Double(filter.pointPixelScale))
        let boundsPoints = ScreenRect(
            x: Double(display.frame.origin.x),
            y: Double(display.frame.origin.y),
            width: Double(display.frame.size.width),
            height: Double(display.frame.size.height)
        )
        let nativeW = max(1, Int((boundsPoints.width * scale).rounded()))
        let nativeH = max(1, Int((boundsPoints.height * scale).rounded()))
        let targetSize = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: nativeW,
            nativeHeight: nativeH,
            maxDimension: maxDimension
        )

        let config = makeStreamConfiguration(
            width: targetSize.width,
            height: targetSize.height,
            downscaled: targetSize.width < nativeW || targetSize.height < nativeH,
            ignoreShadows: false
        )
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        return try finalizeImage(
            image: image,
            boundsPoints: boundsPoints,
            backingScale: scale,
            target: .screen,
            screenId: display.displayID,
            windowId: nil,
            outputDirectory: outputDirectory
        )
    }

    private static func captureWindow(
        content: SCShareableContent,
        windowID: UInt32?,
        maxDimension: Int?,
        outputDirectory: URL
    ) async throws -> ScreenshotResult {
        let window: SCWindow
        if let wid = windowID {
            guard let found = content.windows.first(where: { $0.windowID == wid }) else {
                throw FrameError.windowNotFound(wid)
            }
            window = found
        } else {
            guard let front = content.windows.first(where: {
                $0.windowLayer == 0
                    && $0.isOnScreen
                    && $0.frame.width >= 1
                    && $0.frame.height >= 1
                    && $0.owningApplication != nil
            }) else {
                throw FrameError.noFocusedWindow
            }
            window = front
        }

        let filter = SCContentFilter(desktopIndependentWindow: window)
        let scale = max(1.0, Double(filter.pointPixelScale))
        let boundsPoints = ScreenRect(
            x: Double(window.frame.origin.x),
            y: Double(window.frame.origin.y),
            width: Double(window.frame.size.width),
            height: Double(window.frame.size.height)
        )
        let nativeW = max(1, Int((boundsPoints.width * scale).rounded()))
        let nativeH = max(1, Int((boundsPoints.height * scale).rounded()))
        let targetSize = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: nativeW,
            nativeHeight: nativeH,
            maxDimension: maxDimension
        )

        let config = makeStreamConfiguration(
            width: targetSize.width,
            height: targetSize.height,
            downscaled: targetSize.width < nativeW || targetSize.height < nativeH,
            ignoreShadows: true
        )
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        let matchedDisplayId = bestDisplay(for: boundsPoints, displays: content.displays)?.displayID

        return try finalizeImage(
            image: image,
            boundsPoints: boundsPoints,
            backingScale: scale,
            target: .window,
            screenId: matchedDisplayId,
            windowId: window.windowID,
            outputDirectory: outputDirectory
        )
    }

    private static func captureRegion(
        content: SCShareableContent,
        rect: ScreenRect,
        screenID: UInt32?,
        maxDimension: Int?,
        outputDirectory: URL
    ) async throws -> ScreenshotResult {
        let display: SCDisplay
        if let sid = screenID {
            display = try selectDisplay(from: content.displays, screenID: sid)
        } else if let best = bestDisplay(for: rect, displays: content.displays) {
            display = best
        } else {
            throw FrameError.noDisplaysAvailable
        }

        let displayBounds = ScreenRect(
            x: Double(display.frame.origin.x),
            y: Double(display.frame.origin.y),
            width: Double(display.frame.size.width),
            height: Double(display.frame.size.height)
        )

        // Intersect requested region with the selected display frame so crop coordinates stay in bounds.
        let ix0 = max(rect.minX, displayBounds.minX)
        let iy0 = max(rect.minY, displayBounds.minY)
        let ix1 = min(rect.maxX, displayBounds.maxX)
        let iy1 = min(rect.maxY, displayBounds.maxY)
        guard ix1 > ix0, iy1 > iy0 else {
            throw FrameError.invalidArguments("Requested capture region does not intersect display \(display.displayID)")
        }
        let clippedBounds = ScreenRect(x: ix0, y: iy0, width: ix1 - ix0, height: iy1 - iy0)

        let filter = SCContentFilter(display: display, excludingWindows: [])
        let scale = max(1.0, Double(filter.pointPixelScale))
        let nativeW = max(1, Int((displayBounds.width * scale).rounded()))
        let nativeH = max(1, Int((displayBounds.height * scale).rounded()))

        let config = makeStreamConfiguration(
            width: nativeW,
            height: nativeH,
            downscaled: false,
            ignoreShadows: false
        )
        let fullImage = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)

        let pxPerPtX = Double(fullImage.width) / displayBounds.width
        let pxPerPtY = Double(fullImage.height) / displayBounds.height
        let cropX = max(0, min(fullImage.width - 1, Int(((clippedBounds.x - displayBounds.x) * pxPerPtX).rounded())))
        let cropY = max(0, min(fullImage.height - 1, Int(((clippedBounds.y - displayBounds.y) * pxPerPtY).rounded())))
        let cropW = max(1, min(fullImage.width - cropX, Int((clippedBounds.width * pxPerPtX).rounded())))
        let cropH = max(1, min(fullImage.height - cropY, Int((clippedBounds.height * pxPerPtY).rounded())))

        guard let cropped = fullImage.cropping(to: CGRect(x: cropX, y: cropY, width: cropW, height: cropH)) else {
            throw FrameError.captureFailed("failed to crop display image to requested region")
        }

        let targetSize = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: cropped.width,
            nativeHeight: cropped.height,
            maxDimension: maxDimension
        )
        let finalImage: CGImage
        if targetSize.width < cropped.width || targetSize.height < cropped.height {
            finalImage = try downscaleCGImage(cropped, width: targetSize.width, height: targetSize.height)
        } else {
            finalImage = cropped
        }

        return try finalizeImage(
            image: finalImage,
            boundsPoints: clippedBounds,
            backingScale: scale,
            target: .region,
            screenId: display.displayID,
            windowId: nil,
            outputDirectory: outputDirectory
        )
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

    private static func selectDisplay(from displays: [SCDisplay], screenID: UInt32?) throws -> SCDisplay {
        guard !displays.isEmpty else {
            throw FrameError.noDisplaysAvailable
        }
        if let sid = screenID {
            guard let found = displays.first(where: { $0.displayID == sid }) else {
                throw FrameError.screenNotFound(sid)
            }
            return found
        }
        let mainId = CGMainDisplayID()
        return displays.first(where: { $0.displayID == mainId }) ?? displays[0]
    }

    private static func bestDisplay(for rect: ScreenRect, displays: [SCDisplay]) -> SCDisplay? {
        guard !displays.isEmpty else { return nil }
        let mainId = CGMainDisplayID()
        return displays.max { lhs, rhs in
            let lRect = ScreenRect(
                x: Double(lhs.frame.origin.x),
                y: Double(lhs.frame.origin.y),
                width: Double(lhs.frame.size.width),
                height: Double(lhs.frame.size.height)
            )
            let rRect = ScreenRect(
                x: Double(rhs.frame.origin.x),
                y: Double(rhs.frame.origin.y),
                width: Double(rhs.frame.size.width),
                height: Double(rhs.frame.size.height)
            )
            let lArea = rect.intersectionArea(with: lRect)
            let rArea = rect.intersectionArea(with: rRect)
            if lArea == rArea {
                return lhs.displayID != mainId && rhs.displayID == mainId
            }
            return lArea < rArea
        }
    }

    private static func downscaleCGImage(_ image: CGImage, width: Int, height: Int) throws -> CGImage {
        let colorSpace = image.colorSpace ?? CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            throw FrameError.captureFailed("failed to create CGContext for downscaling")
        }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        guard let scaled = ctx.makeImage() else {
            throw FrameError.captureFailed("failed to render downscaled CGImage")
        }
        return scaled
    }

    private static func encodePNG(_ image: CGImage) throws -> Data {
        let data = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            data as CFMutableData,
            UTType.png.identifier as CFString,
            1,
            nil
        ) else {
            throw FrameError.captureFailed("failed to initialize PNG ImageIO destination")
        }
        CGImageDestinationAddImage(destination, image, nil)
        guard CGImageDestinationFinalize(destination) else {
            throw FrameError.captureFailed("failed to finalize PNG encoding")
        }
        return data as Data
    }

    private static func finalizeImage(
        image: CGImage,
        boundsPoints: ScreenRect,
        backingScale: Double,
        target: ScreenshotTarget,
        screenId: UInt32?,
        windowId: UInt32?,
        outputDirectory: URL
    ) throws -> ScreenshotResult {
        let pngData = try encodePNG(image)
        let unixMs = UInt64(max(0, Date().timeIntervalSince1970 * 1_000.0))
        let filename = FrameCaptureStorage.makeFilename(target: target, unixMs: unixMs)
        let writtenURL = try FrameCaptureStorage.writeAtomicSecureFile(
            data: pngData,
            directory: outputDirectory,
            filename: filename
        )
        let scales = FrameCaptureMath.effectiveScales(
            imageWidth: image.width,
            imageHeight: image.height,
            boundsPoints: boundsPoints
        )
        return ScreenshotResult(
            path: writtenURL.path,
            boundsPoints: boundsPoints,
            imageWidth: image.width,
            imageHeight: image.height,
            backingScale: backingScale,
            effectiveScaleX: scales.scaleX,
            effectiveScaleY: scales.scaleY,
            target: target.rawValue,
            screenId: screenId,
            windowId: windowId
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
}
