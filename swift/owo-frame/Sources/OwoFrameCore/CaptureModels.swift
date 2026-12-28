import CoreGraphics
import Darwin
import Foundation
import OwoCtlSwift

/// Supported capture targets for `frame.screenshot`.
public enum ScreenshotTarget: String, Codable, Sendable, CaseIterable, Equatable, Hashable {
    case screen
    case window
    case region
}

/// Typed output payload returned by `frame.screenshot`.
public struct ScreenshotResult: Codable, Sendable, Equatable, Hashable {
    public let path: String
    public let boundsPoints: ScreenRect
    public let imageWidth: Int
    public let imageHeight: Int
    public let backingScale: Double
    public let effectiveScaleX: Double
    public let effectiveScaleY: Double
    public let target: String
    public let screenId: UInt32?
    public let windowId: UInt32?

    enum CodingKeys: String, CodingKey {
        case path
        case boundsPoints = "bounds_points"
        case imageWidth = "image_width"
        case imageHeight = "image_height"
        case backingScale = "backing_scale"
        case effectiveScaleX = "effective_scale_x"
        case effectiveScaleY = "effective_scale_y"
        case target
        case screenId = "screen_id"
        case windowId = "window_id"
    }

    public init(
        path: String,
        boundsPoints: ScreenRect,
        imageWidth: Int,
        imageHeight: Int,
        backingScale: Double,
        effectiveScaleX: Double,
        effectiveScaleY: Double,
        target: String,
        screenId: UInt32? = nil,
        windowId: UInt32? = nil
    ) {
        self.path = path
        self.boundsPoints = boundsPoints
        self.imageWidth = imageWidth
        self.imageHeight = imageHeight
        self.backingScale = backingScale
        self.effectiveScaleX = effectiveScaleX
        self.effectiveScaleY = effectiveScaleY
        self.target = target
        self.screenId = screenId
        self.windowId = windowId
    }
}

/// Shareable window surface metadata returned by `FrameCaptureSnapshot.surfaces`.
public struct CaptureWindowSurface: Sendable, Equatable, Hashable {
    public let windowId: UInt32
    public let bounds: ScreenRect
    public let isOnScreen: Bool
    public let layer: Int
    public let hasOwner: Bool

    public init(
        windowId: UInt32,
        bounds: ScreenRect,
        isOnScreen: Bool = true,
        layer: Int = 0,
        hasOwner: Bool = true
    ) {
        self.windowId = windowId
        self.bounds = bounds
        self.isOnScreen = isOnScreen
        self.layer = layer
        self.hasOwner = hasOwner
    }
}

/// Shareable display and window snapshot returned by the raw-pixel capture OS port.
public struct CaptureSurfaceSnapshot: Sendable, Equatable, Hashable {
    public let displays: [DisplayInfo]
    public let windows: [CaptureWindowSurface]

    public init(displays: [DisplayInfo], windows: [CaptureWindowSurface]) {
        self.displays = displays
        self.windows = windows
    }
}

/// Raw pixel buffer and backing scale returned by the raw-pixel capture OS port.
public struct RawCaptureImage: @unchecked Sendable {
    public let image: CGImage
    public let backingScale: Double

    public init(image: CGImage, backingScale: Double) {
        self.image = image
        self.backingScale = backingScale
    }
}

/// Immutable per-capture surface snapshot opened by `FrameCaptureBackend.openSnapshot()`.
///
/// Scoping pixel grabs to a single snapshot eliminates mutable cross-capture `SCShareableContent`
/// caches, prevents concurrent overwrite races, and releases OS handles when the capture finishes.
public protocol FrameCaptureSnapshot: Sendable {
    var surfaces: CaptureSurfaceSnapshot { get }
    func captureDisplayImage(
        displayID: UInt32,
        pixelWidth: Int,
        pixelHeight: Int,
        downscaled: Bool
    ) async throws -> RawCaptureImage
    func captureWindowImage(
        windowID: UInt32,
        maxDimension: Int?
    ) async throws -> RawCaptureImage
}

/// Narrow raw-pixel OS port for screenshot capture (backed by `ScreenCaptureKit` in the app
/// and synthetic pixel buffers in tests). Target resolution, clipping, cropping, downscaling,
/// PNG encoding, clock-stamped `0600` persistence, and bounded timeout live in `FrameCapturePipeline`.
public protocol FrameCaptureBackend: Sendable {
    func openSnapshot() async throws -> any FrameCaptureSnapshot
}

/// Pure scaling and coordinate helpers for screenshot captures.
public enum FrameCaptureMath {
    /// Computes target pixel dimensions from native capture size and optional `maxDimension`,
    /// preserving aspect ratio and never upscaling.
    public static func scaledPixelDimensions(
        nativeWidth: Int,
        nativeHeight: Int,
        maxDimension: Int?
    ) -> (width: Int, height: Int) {
        let clampedW = max(1, nativeWidth)
        let clampedH = max(1, nativeHeight)
        guard let maxDim = maxDimension, maxDim > 0 else {
            return (clampedW, clampedH)
        }
        let longest = max(clampedW, clampedH)
        guard longest > maxDim else {
            return (clampedW, clampedH)
        }
        let factor = Double(maxDim) / Double(longest)
        let scaledW = max(1, Int((Double(clampedW) * factor).rounded()))
        let scaledH = max(1, Int((Double(clampedH) * factor).rounded()))
        return (scaledW, scaledH)
    }

    /// Computes effective image-pixels-per-logical-point scale factors along X and Y.
    public static func effectiveScales(
        imageWidth: Int,
        imageHeight: Int,
        boundsPoints: ScreenRect
    ) -> (scaleX: Double, scaleY: Double) {
        guard boundsPoints.width > 0, boundsPoints.height > 0 else {
            return (1.0, 1.0)
        }
        return (
            Double(imageWidth) / boundsPoints.width,
            Double(imageHeight) / boundsPoints.height
        )
    }
}

/// Secure `0700` directory + atomic `0600` `O_NOFOLLOW` file storage for screenshot captures.
public enum FrameCaptureStorage {
    /// Resolves `~/.owo/global/captures` via `$OWO_HOME/global/captures` -> `$HOME/.owo/global/captures`.
    public static func defaultCaptureDirectory(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let owoHome: URL
        if let raw = environment["OWO_HOME"], !raw.isEmpty {
            owoHome = URL(fileURLWithPath: raw, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            owoHome = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        } else {
            owoHome = FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent(".owo", isDirectory: true)
        }
        return owoHome
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("captures", isDirectory: true)
    }

    /// Generates a unique collision-free capture filename.
    public static func makeFilename(target: ScreenshotTarget, unixMs: UInt64) -> String {
        let suffix = UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(8).lowercased()
        return "frame-\(target.rawValue)-\(unixMs)-\(suffix).png"
    }

    /// Ensures `directory` exists with `0700` permissions (refusing symlinks) and writes `data`
    /// atomically as a `0600` regular file (`O_NOFOLLOW`, `O_CREAT | O_EXCL`).
    public static func writeAtomicSecureFile(
        data: Data,
        directory: URL,
        filename: String
    ) throws -> URL {
        guard !filename.isEmpty, !filename.contains("/"), filename != ".", filename != ".." else {
            throw FrameError.invalidArguments("Invalid capture filename '\(filename)'")
        }

        let dirPath = directory.standardizedFileURL.path
        try ensureSocketDir(dirPath)

        // Verify directory itself is not a symlink and enforce 0700.
        var dirStat = Darwin.stat()
        guard Darwin.lstat(dirPath, &dirStat) == 0 else {
            let code = errno
            throw FrameError.captureFailed("lstat failed on capture dir: \(String(cString: Darwin.strerror(code)))")
        }
        guard (dirStat.st_mode & S_IFMT) == S_IFDIR else {
            throw FrameError.captureFailed("capture directory path is not a regular directory")
        }
        let expectedUid = Darwin.geteuid()
        guard dirStat.st_uid == expectedUid else {
            throw FrameError.captureFailed("capture directory owner uid \(dirStat.st_uid) does not match \(expectedUid)")
        }
        if (dirStat.st_mode & 0o777) != 0o700 {
            _ = Darwin.chmod(dirPath, mode_t(0o700))
        }

        let finalURL = directory.appendingPathComponent(filename, isDirectory: false)
        let tmpName = ".tmp-\(UUID().uuidString.lowercased()).png"
        let tmpURL = directory.appendingPathComponent(tmpName, isDirectory: false)

        let fd = Darwin.open(
            tmpURL.path,
            O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW | O_CLOEXEC,
            mode_t(0o600)
        )
        guard fd >= 0 else {
            let code = errno
            throw FrameError.captureFailed("open failed for capture file: \(String(cString: Darwin.strerror(code)))")
        }

        var cleanupTmp = true
        defer {
            if cleanupTmp {
                _ = Darwin.unlink(tmpURL.path)
            }
        }

        do {
            guard Darwin.fchmod(fd, mode_t(0o600)) == 0 else {
                let code = errno
                _ = Darwin.close(fd)
                throw FrameError.captureFailed("fchmod 0600 failed: \(String(cString: Darwin.strerror(code)))")
            }

            try data.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return }
                var written = 0
                while written < raw.count {
                    let n = Darwin.write(fd, base.advanced(by: written), raw.count - written)
                    if n < 0 {
                        let code = errno
                        if code == EINTR { continue }
                        throw FrameError.captureFailed("write failed: \(String(cString: Darwin.strerror(code)))")
                    }
                    written += n
                }
            }

            guard Darwin.close(fd) == 0 else {
                let code = errno
                throw FrameError.captureFailed("close failed: \(String(cString: Darwin.strerror(code)))")
            }
        } catch {
            _ = Darwin.close(fd)
            throw error
        }

        // Refuse to overwrite a symlink at finalPath.
        var finalStat = Darwin.stat()
        if Darwin.lstat(finalURL.path, &finalStat) == 0 {
            if (finalStat.st_mode & S_IFMT) == S_IFLNK {
                throw FrameError.captureFailed("refusing to overwrite symlink at capture destination")
            }
        }

        guard Darwin.rename(tmpURL.path, finalURL.path) == 0 else {
            let code = errno
            throw FrameError.captureFailed("atomic rename failed: \(String(cString: Darwin.strerror(code)))")
        }
        cleanupTmp = false
        return finalURL
    }
}
