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
/// - Pixel cropping, `CGContext` downscaling (with HDR/extended-RGB sRGB fallback), and `ImageIO` PNG encoding,
/// - Pre-write finite metadata validation, deterministic `FrameClock` filename stamping, and `0600` persistence.
public enum FrameCapturePipeline {
    public static let defaultTimeoutMs: Int = 10_000
    private static let maxSupportedPixelDimension: Int = 65_536

    public static func capture(
        backend: any FrameCaptureBackend,
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        resolveFocusedWindowID: (@Sendable () -> UInt32?)? = nil,
        rect: ScreenRect?,
        maxDimension: Int?,
        outputDirectory: URL,
        requestedOutPath: String? = nil,
        clock: any FrameClock,
        timeoutMs: Int = defaultTimeoutMs
    ) throws -> ScreenshotResult {
        if let requestedOutPath {
            _ = try FrameCaptureStorage.validateOutPath(requestedOutPath)
        }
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
                    resolveFocusedWindowID: resolveFocusedWindowID,
                    rect: rect,
                    maxDimension: maxDimension
                )
                box.set(.success(stage))
            } catch is CancellationError {
                box.set(.failure(FrameError.captureFailed("screenshot capture cancelled")))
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

        // Pixel cropping, downscaling, metadata validation, PNG encoding, and file persistence run
        // synchronously after the bounded OS grab succeeds so a timed-out capture never writes files.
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

        // Validate all response scalars BEFORE touching disk to preserve 0-files-on-error.
        guard stage.boundsPoints.isFiniteAndValid, stage.backingScale.isFinite, stage.backingScale >= 1.0 else {
            throw FrameError.captureFailed("capture produced non-finite bounds or backing scale")
        }
        let scales = FrameCaptureMath.effectiveScales(
            imageWidth: finalImage.width,
            imageHeight: finalImage.height,
            boundsPoints: stage.boundsPoints
        )
        guard scales.scaleX.isFinite, scales.scaleY.isFinite, scales.scaleX > 0, scales.scaleY > 0 else {
            throw FrameError.invalidArguments("Requested capture region is too small to map finite pixel scale")
        }

        let pngData = try encodePNG(finalImage)
        let filename = FrameCaptureStorage.makeFilename(target: target, unixMs: clock.nowUnixMs())
        let writtenURL = try FrameCaptureStorage.stageValidateAndPromote(
            data: pngData,
            directory: outputDirectory,
            filename: filename,
            requestedOutPath: requestedOutPath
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

    private static func selectDisplay(from displays: [DisplayInfo], screenID: UInt32?) throws -> DisplayInfo {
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
    /// 1. Explicit `windowID` matches `surfaces.windows` or fails with `FrameError.windowNotFound`.
    /// 2. Omitted `windowID` prefers `preferredFocusedWindowID` (when AX-trusted and present with finite bounds >= 1pt).
    /// 3. Fallback selects the frontmost on-screen layer-0 owned window in `surfaces.windows`.
    private static func selectWindow(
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
               $0.windowId == focusedID
                   && $0.bounds.isFiniteAndValid
                   && $0.bounds.width >= 1
                   && $0.bounds.height >= 1
           })
        {
            return focused
        }
        guard let front = windows.first(where: {
            $0.layer == 0
                && $0.isOnScreen
                && $0.bounds.isFiniteAndValid
                && $0.bounds.width >= 1
                && $0.bounds.height >= 1
                && $0.hasOwner
        }) else {
            throw FrameError.noFocusedWindow
        }
        return front
    }

    internal static func clipRegion(_ rect: ScreenRect, to display: DisplayInfo) throws -> ScreenRect {
        guard rect.isFiniteAndValid else {
            throw FrameError.invalidArguments("frame.screenshot target 'region' requires a finite positive 'rect'")
        }
        let displayBounds = display.frame
        guard displayBounds.isFiniteAndValid else {
            throw FrameError.captureFailed("display \(display.displayId) has invalid frame")
        }
        let ix0 = max(rect.minX, displayBounds.minX)
        let iy0 = max(rect.minY, displayBounds.minY)
        let ix1 = min(rect.maxX, displayBounds.maxX)
        let iy1 = min(rect.maxY, displayBounds.maxY)
        let clippedW = ix1 - ix0
        let clippedH = iy1 - iy0
        guard clippedW.isFinite, clippedH.isFinite, clippedW > 0, clippedH > 0 else {
            throw FrameError.invalidArguments("Requested capture region does not intersect display \(display.displayId)")
        }
        return ScreenRect(x: ix0, y: iy0, width: clippedW, height: clippedH)
    }

    // MARK: - Async OS Acquisition

    private static func acquireRawStage(
        backend: any FrameCaptureBackend,
        target: ScreenshotTarget,
        screenID: UInt32?,
        windowID: UInt32?,
        resolveFocusedWindowID: (@Sendable () -> UInt32?)?,
        rect: ScreenRect?,
        maxDimension: Int?
    ) async throws -> RawCaptureStage {
        try Task.checkCancellation()
        let snapshot = try await backend.openSnapshot()
        let surfaces = snapshot.surfaces
        try Task.checkCancellation()

        switch target {
        case .screen:
            let display = try selectDisplay(from: surfaces.displays, screenID: screenID)
            let native = try nativePixelSize(for: display)
            let targetSize = FrameCaptureMath.scaledPixelDimensions(
                nativeWidth: native.width,
                nativeHeight: native.height,
                maxDimension: maxDimension
            )
            let raw = try await snapshot.captureDisplayImage(
                displayID: display.displayId,
                pixelWidth: targetSize.width,
                pixelHeight: targetSize.height,
                downscaled: targetSize.width < native.width || targetSize.height < native.height
            )
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: display.frame,
                cropDisplayFrame: nil,
                backingScale: validatedScale(raw.backingScale),
                screenId: display.displayId,
                windowId: nil
            )

        case .window:
            let preferredFocusedID = windowID == nil ? resolveFocusedWindowID?() : nil
            try Task.checkCancellation()
            let window = try selectWindow(
                from: surfaces.windows,
                windowID: windowID,
                preferredFocusedWindowID: preferredFocusedID
            )
            guard window.bounds.isFiniteAndValid else {
                throw FrameError.captureFailed("window \(window.windowId) has invalid bounds")
            }
            let matchedDisplay = FrameGeometry.displayContaining(rect: window.bounds, displays: surfaces.displays)
            let raw = try await snapshot.captureWindowImage(
                windowID: window.windowId,
                maxDimension: maxDimension
            )
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: window.bounds,
                cropDisplayFrame: nil,
                backingScale: validatedScale(raw.backingScale),
                screenId: matchedDisplay?.displayId,
                windowId: window.windowId
            )

        case .region:
            guard let rect, rect.isFiniteAndValid else {
                throw FrameError.invalidArguments("frame.screenshot target 'region' requires a finite positive 'rect'")
            }
            let display: DisplayInfo
            if let sid = screenID {
                display = try selectDisplay(from: surfaces.displays, screenID: sid)
            } else if let best = FrameGeometry.displayContaining(rect: rect, displays: surfaces.displays) {
                display = best
            } else {
                throw FrameError.noDisplaysAvailable
            }
            let clippedBounds = try clipRegion(rect, to: display)
            let native = try nativePixelSize(for: display)
            let raw = try await snapshot.captureDisplayImage(
                displayID: display.displayId,
                pixelWidth: native.width,
                pixelHeight: native.height,
                downscaled: false
            )
            return RawCaptureStage(
                image: raw.image,
                boundsPoints: clippedBounds,
                cropDisplayFrame: display.frame,
                backingScale: validatedScale(raw.backingScale),
                screenId: display.displayId,
                windowId: nil
            )
        }
    }

    private static func validatedScale(_ rawScale: Double) -> Double {
        rawScale.isFinite ? max(1.0, rawScale) : 1.0
    }

    private static func nativePixelSize(for display: DisplayInfo) throws -> (width: Int, height: Int) {
        guard display.frame.isFiniteAndValid else {
            throw FrameError.captureFailed("display \(display.displayId) has invalid frame")
        }
        guard display.scale.isFinite, display.scale > 0 else {
            throw FrameError.captureFailed("display \(display.displayId) has invalid backing scale")
        }
        let scale = max(1.0, display.scale)
        let w = try clampedPixelCount(display.frame.width * scale)
        let h = try clampedPixelCount(display.frame.height * scale)
        return (w, h)
    }

    private static func clampedPixelCount(_ value: Double) throws -> Int {
        guard value.isFinite else {
            throw FrameError.captureFailed("non-finite pixel dimension")
        }
        let rounded = value.rounded()
        guard rounded >= 1.0, rounded <= Double(maxSupportedPixelDimension) else {
            throw FrameError.captureFailed("pixel dimension out of supported range")
        }
        return Int(rounded)
    }

    // MARK: - Pixel Processing & PNG Encoding

    internal static func cropImage(
        _ fullImage: CGImage,
        clippedBounds: ScreenRect,
        displayBounds: ScreenRect
    ) throws -> CGImage {
        guard displayBounds.isFiniteAndValid,
              clippedBounds.isFiniteAndValid,
              fullImage.width > 0,
              fullImage.height > 0
        else {
            throw FrameError.captureFailed("cannot crop invalid display image or bounds")
        }
        let pxPerPtX = Double(fullImage.width) / displayBounds.width
        let pxPerPtY = Double(fullImage.height) / displayBounds.height
        guard pxPerPtX.isFinite, pxPerPtY.isFinite, pxPerPtX > 0, pxPerPtY > 0 else {
            throw FrameError.captureFailed("non-finite pixel-to-point ratio for crop")
        }

        let maxXIdx = Double(fullImage.width - 1)
        let maxYIdx = Double(fullImage.height - 1)
        let rawCropX = ((clippedBounds.x - displayBounds.x) * pxPerPtX).rounded()
        let rawCropY = ((clippedBounds.y - displayBounds.y) * pxPerPtY).rounded()
        guard rawCropX.isFinite, rawCropY.isFinite else {
            throw FrameError.captureFailed("non-finite crop origin")
        }
        let cropX = Int(min(maxXIdx, max(0.0, rawCropX)))
        let cropY = Int(min(maxYIdx, max(0.0, rawCropY)))

        let rawCropW = (clippedBounds.width * pxPerPtX).rounded()
        let rawCropH = (clippedBounds.height * pxPerPtY).rounded()
        guard rawCropW.isFinite, rawCropH.isFinite else {
            throw FrameError.captureFailed("non-finite crop size")
        }
        let cropW = Int(min(Double(fullImage.width - cropX), max(1.0, rawCropW)))
        let cropH = Int(min(Double(fullImage.height - cropY), max(1.0, rawCropH)))

        guard let cropped = fullImage.cropping(to: CGRect(x: cropX, y: cropY, width: cropW, height: cropH)) else {
            throw FrameError.captureFailed("failed to crop display image to requested region")
        }
        return cropped
    }

    internal static func downscaleCGImage(_ image: CGImage, width: Int, height: Int) throws -> CGImage {
        guard width > 0, height > 0 else {
            throw FrameError.captureFailed("downscale target dimensions must be positive")
        }
        let srgbFallback = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
        let preferredSpace: CGColorSpace
        if let cs = image.colorSpace,
           cs.model == .rgb,
           !CGColorSpaceUsesExtendedRange(cs),
           !CGColorSpaceUsesITUR_2100TF(cs)
        {
            preferredSpace = cs
        } else {
            preferredSpace = srgbFallback
        }

        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue
        let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: preferredSpace,
            bitmapInfo: bitmapInfo
        ) ?? CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: srgbFallback,
            bitmapInfo: bitmapInfo
        )

        guard let ctx else {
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
}
