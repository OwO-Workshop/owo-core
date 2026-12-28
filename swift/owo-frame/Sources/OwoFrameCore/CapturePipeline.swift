import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

private final class CaptureOutcomeBox<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var outcome: Result<Value, Error>?

    func set(_ value: Result<Value, Error>) {
        lock.withLock { outcome = value }
    }

    func get() -> Result<Value, Error>? {
        lock.withLock { outcome }
    }
}

private struct RawCaptureStage: @unchecked Sendable {
    let image: CGImage
    let boundsPoints: ScreenRect
    let cropDisplayFrame: ScreenRect?
    let backingScale: Double
    let screenId: UInt32?
    let windowId: UInt32?
}

/// Deepened, testable screenshot capture pipeline owned by `OwoFrameCore`.
///
/// Consumes a narrow raw-pixel `FrameCaptureBackend` and performs:
/// - Canonical display/window resolution (`FrameGeometry.displayContaining`),
/// - Region-to-display intersection clipping and disjoint rejection,
/// - Bounded capture timeout enforcement with task cancellation,
/// - Pixel cropping, `CGContext` downscaling, and `ImageIO` PNG encoding,
/// - Deterministic `FrameClock` filename stamping and atomic `0600` (`O_NOFOLLOW`) persistence.
public enum FrameCapturePipeline {
    public static let defaultTimeoutMs: Int = 10_000

    public static func capture(
        backend: any FrameCaptureBackend,
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        preferredFocusedWindowID: UInt32? = nil,
        rect: ScreenRect?,
        maxDimension: Int?,
        outputDirectory: URL,
        clock: any FrameClock,
        timeoutMs: Int = defaultTimeoutMs
    ) throws -> ScreenshotResult {
        let boundedTimeoutMs = max(1, timeoutMs)
        let box = CaptureOutcomeBox<RawCaptureStage>()
        let semaphore = DispatchSemaphore(value: 0)

        let task = Task.detached(priority: .userInitiated) {
            do {
                let stage = try await acquireRawStage(
                    backend: backend,
                    target: target,
                    screenID: screenID,
                    windowID: windowID,
                    preferredFocusedWindowID: preferredFocusedWindowID,
                    rect: rect,
                    maxDimension: maxDimension
                )
                box.set(.success(stage))
            } catch is CancellationError {
                box.set(.failure(FrameError.captureTimeout(timeoutMs: boundedTimeoutMs)))
            } catch {
                box.set(.failure(error))
            }
            semaphore.signal()
        }

        if semaphore.wait(timeout: .now() + .milliseconds(boundedTimeoutMs)) == .timedOut {
            task.cancel()
            throw FrameError.captureTimeout(timeoutMs: boundedTimeoutMs)
        }

        guard let outcome = box.get() else {
            throw FrameError.captureFailed("screenshot task terminated without result")
        }
        let stage = try outcome.get()

        // Pixel cropping, downscaling, PNG encoding, and file persistence run only after
        // the bounded OS grab succeeds so a timed-out capture never writes stray files.
        let croppedImage: CGImage
        if let displayFrame = stage.cropDisplayFrame {
            croppedImage = try cropImage(
                stage.image,
                clippedBounds: stage.boundsPoints,
                displayBounds: displayFrame
            )
        } else {
            croppedImage = stage.image
        }

        let targetSize = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: croppedImage.width,
            nativeHeight: croppedImage.height,
            maxDimension: maxDimension
        )
        let finalImage: CGImage
        if targetSize.width < croppedImage.width || targetSize.height < croppedImage.height {
            finalImage = try downscaleCGImage(croppedImage, width: targetSize.width, height: targetSize.height)
        } else {
            finalImage = croppedImage
        }

        let pngData = try encodePNG(finalImage)
        let filename = FrameCaptureStorage.makeFilename(target: target, unixMs: clock.nowUnixMs())
        let writtenURL = try FrameCaptureStorage.writeAtomicSecureFile(
            data: pngData,
            directory: outputDirectory,
            filename: filename
        )
        let scales = FrameCaptureMath.effectiveScales(
            imageWidth: finalImage.width,
            imageHeight: finalImage.height,
            boundsPoints: stage.boundsPoints
        )

        return ScreenshotResult(
            path: writtenURL.path,
            boundsPoints: stage.boundsPoints,
            imageWidth: finalImage.width,
            imageHeight: finalImage.height,
            backingScale: stage.backingScale,
            effectiveScaleX: scales.scaleX,
            effectiveScaleY: scales.scaleY,
            target: target.rawValue,
            screenId: stage.screenId,
            windowId: stage.windowId
        )
    }

    // MARK: - Canonical Surface Resolution & Clipping

    public static func selectDisplay(from displays: [DisplayInfo], screenID: UInt32?) throws -> DisplayInfo {
        guard !displays.isEmpty else {
            throw FrameError.noDisplaysAvailable
        }
        if let sid = screenID {
            guard let found = displays.first(where: { $0.displayId == sid }) else {
                throw FrameError.screenNotFound(sid)
            }
            return found
        }
        return displays.first(where: \.primary) ?? displays[0]
    }

    /// Canonical window selection rule:
    /// 1. Explicit `windowID` matches `snapshot.windows` or fails with `FrameError.windowNotFound`.
    /// 2. Omitted `windowID` prefers `preferredFocusedWindowID` (when AX-trusted and present with valid bounds).
    /// 3. Fallback selects the frontmost on-screen layer-0 owned window in `snapshot.windows`.
    public static func selectWindow(
        from windows: [CaptureWindowSurface],
        windowID: UInt32?,
        preferredFocusedWindowID: UInt32?
    ) throws -> CaptureWindowSurface {
        if let wid = windowID {
            guard let found = windows.first(where: { $0.windowId == wid }) else {
                throw FrameError.windowNotFound(wid)
            }
            return found
        }
        if let focusedID = preferredFocusedWindowID,
           let focused = windows.first(where: {
               $0.windowId == focusedID && $0.bounds.width >= 1 && $0.bounds.height >= 1
           })
        {
            return focused
        }
        guard let front = windows.first(where: {
            $0.layer == 0
                && $0.isOnScreen
                && $0.bounds.width >= 1
                && $0.bounds.height >= 1
                && $0.hasOwner
        }) else {
            throw FrameError.noFocusedWindow
        }
        return front
    }

    public static func clipRegion(_ rect: ScreenRect, to display: DisplayInfo) throws -> ScreenRect {
        let displayBounds = display.frame
        let ix0 = max(rect.minX, displayBounds.minX)
        let iy0 = max(rect.minY, displayBounds.minY)
        let ix1 = min(rect.maxX, displayBounds.maxX)
        let iy1 = min(rect.maxY, displayBounds.maxY)
        guard ix1 > ix0, iy1 > iy0 else {
            throw FrameError.invalidArguments("Requested capture region does not intersect display \(display.displayId)")
        }
        return ScreenRect(x: ix0, y: iy0, width: ix1 - ix0, height: iy1 - iy0)
    }

    // MARK: - Async OS Acquisition

    private static func acquireRawStage(
        backend: any FrameCaptureBackend,
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        preferredFocusedWindowID: UInt32?,
        rect: ScreenRect?,
        maxDimension: Int?
    ) async throws -> RawCaptureStage {
        try Task.checkCancellation()
        let snapshot = try await backend.shareableSurfaces()
        try Task.checkCancellation()

        switch target {
        case .screen:
            let display = try selectDisplay(from: snapshot.displays, screenID: screenID)
            guard display.frame.isFiniteAndValid else {
                throw FrameError.captureFailed("display \(display.displayId) has invalid frame")
            }
            let scale = max(1.0, display.scale)
            let nativeW = max(1, Int((display.frame.width * scale).rounded()))
            let nativeH = max(1, Int((display.frame.height * scale).rounded()))
            let targetSize = FrameCaptureMath.scaledPixelDimensions(
                nativeWidth: nativeW,
                nativeHeight: nativeH,
                maxDimension: maxDimension
            )
            let raw = try await backend.captureDisplayImage(
                displayID: display.displayId,
                pixelWidth: targetSize.width,
                pixelHeight: targetSize.height,
                downscaled: targetSize.width < nativeW || targetSize.height < nativeH
            )
            try Task.checkCancellation()
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: display.frame,
                cropDisplayFrame: nil,
                backingScale: max(1.0, raw.backingScale),
                screenId: display.displayId,
                windowId: nil
            )

        case .window:
            let window = try selectWindow(
                from: snapshot.windows,
                windowID: windowID,
                preferredFocusedWindowID: preferredFocusedWindowID
            )
            guard window.bounds.isFiniteAndValid else {
                throw FrameError.captureFailed("window \(window.windowId) has invalid bounds")
            }
            let matchedDisplay = FrameGeometry.displayContaining(rect: window.bounds, displays: snapshot.displays)
            let requestedScale = max(1.0, window.backingScale ?? matchedDisplay?.scale ?? 1.0)
            let nativeW = max(1, Int((window.bounds.width * requestedScale).rounded()))
            let nativeH = max(1, Int((window.bounds.height * requestedScale).rounded()))
            let targetSize = FrameCaptureMath.scaledPixelDimensions(
                nativeWidth: nativeW,
                nativeHeight: nativeH,
                maxDimension: maxDimension
            )
            let raw = try await backend.captureWindowImage(
                windowID: window.windowId,
                pixelWidth: targetSize.width,
                pixelHeight: targetSize.height,
                downscaled: targetSize.width < nativeW || targetSize.height < nativeH
            )
            try Task.checkCancellation()
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: window.bounds,
                cropDisplayFrame: nil,
                backingScale: max(1.0, raw.backingScale),
                screenId: matchedDisplay?.displayId,
                windowId: window.windowId
            )

        case .region:
            guard let rect, rect.isFiniteAndValid else {
                throw FrameError.invalidArguments("frame.screenshot target 'region' requires a finite positive 'rect'")
            }
            let display: DisplayInfo
            if let sid = screenID {
                display = try selectDisplay(from: snapshot.displays, screenID: sid)
            } else if let best = FrameGeometry.displayContaining(rect: rect, displays: snapshot.displays) {
                display = best
            } else {
                throw FrameError.noDisplaysAvailable
            }
            guard display.frame.isFiniteAndValid else {
                throw FrameError.captureFailed("display \(display.displayId) has invalid frame")
            }
            let clippedBounds = try clipRegion(rect, to: display)
            let scale = max(1.0, display.scale)
            let nativeW = max(1, Int((display.frame.width * scale).rounded()))
            let nativeH = max(1, Int((display.frame.height * scale).rounded()))
            let raw = try await backend.captureDisplayImage(
                displayID: display.displayId,
                pixelWidth: nativeW,
                pixelHeight: nativeH,
                downscaled: false
            )
            try Task.checkCancellation()
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: clippedBounds,
                cropDisplayFrame: display.frame,
                backingScale: max(1.0, raw.backingScale),
                screenId: display.displayId,
                windowId: nil
            )
        }
    }

    // MARK: - Pixel Processing & PNG Encoding

    public static func cropImage(
        _ fullImage: CGImage,
        clippedBounds: ScreenRect,
        displayBounds: ScreenRect
    ) throws -> CGImage {
        guard displayBounds.width > 0, displayBounds.height > 0, fullImage.width > 0, fullImage.height > 0 else {
            throw FrameError.captureFailed("cannot crop empty display image")
        }
        let pxPerPtX = Double(fullImage.width) / displayBounds.width
        let pxPerPtY = Double(fullImage.height) / displayBounds.height
        let cropX = max(0, min(fullImage.width - 1, Int(((clippedBounds.x - displayBounds.x) * pxPerPtX).rounded())))
        let cropY = max(0, min(fullImage.height - 1, Int(((clippedBounds.y - displayBounds.y) * pxPerPtY).rounded())))
        let cropW = max(1, min(fullImage.width - cropX, Int((clippedBounds.width * pxPerPtX).rounded())))
        let cropH = max(1, min(fullImage.height - cropY, Int((clippedBounds.height * pxPerPtY).rounded())))

        guard let cropped = fullImage.cropping(to: CGRect(x: cropX, y: cropY, width: cropW, height: cropH)) else {
            throw FrameError.captureFailed("failed to crop display image to requested region")
        }
        return cropped
    }

    public static func downscaleCGImage(_ image: CGImage, width: Int, height: Int) throws -> CGImage {
        let colorSpace = (image.colorSpace?.model == .rgb ? image.colorSpace : nil)
            ?? CGColorSpace(name: CGColorSpace.sRGB)
            ?? CGColorSpaceCreateDeviceRGB()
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

    public static func encodePNG(_ image: CGImage) throws -> Data {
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
}
