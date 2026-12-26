import Foundation

/// Canonical snap zones supported by `frame.snap` (Wave 1).
public enum SnapZone: String, Codable, Sendable, CaseIterable, Equatable, Hashable {
    case left
    case right
    case top
    case bottom
    case maximize

    public var menuTitle: String {
        switch self {
        case .left: return "Left Half"
        case .right: return "Right Half"
        case .top: return "Top Half"
        case .bottom: return "Bottom Half"
        case .maximize: return "Maximize"
        }
    }
}

/// 2D point in logical display points.
public struct ScreenPoint: Codable, Equatable, Sendable, Hashable {
    public let x: Double
    public let y: Double

    public init(x: Double, y: Double) {
        self.x = x
        self.y = y
    }

    public var isFinite: Bool {
        x.isFinite && y.isFinite
    }
}

/// 2D size in logical display points.
public struct ScreenSize: Codable, Equatable, Sendable, Hashable {
    public let width: Double
    public let height: Double

    public init(width: Double, height: Double) {
        self.width = width
        self.height = height
    }

    public var isFiniteAndPositive: Bool {
        width.isFinite && height.isFinite && width > 0 && height > 0
    }
}

/// Rectangle in logical display points (global AX top-left origin unless noted).
public struct ScreenRect: Codable, Equatable, Sendable, Hashable {
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double

    public init(x: Double, y: Double, width: Double, height: Double) {
        self.x = x
        self.y = y
        self.width = width
        self.height = height
    }

    public var minX: Double { x }
    public var maxX: Double { x + width }
    public var minY: Double { y }
    public var maxY: Double { y + height }
    public var midX: Double { x + width / 2.0 }
    public var midY: Double { y + height / 2.0 }
    public var area: Double { max(0, width) * max(0, height) }

    public var isFiniteAndValid: Bool {
        x.isFinite && y.isFinite && width.isFinite && height.isFinite && width > 0 && height > 0
    }

    public func intersects(_ other: ScreenRect) -> Bool {
        intersectionArea(with: other) > 0
    }

    public func intersectionArea(with other: ScreenRect) -> Double {
        let ix = max(0.0, min(maxX, other.maxX) - max(minX, other.minX))
        let iy = max(0.0, min(maxY, other.maxY) - max(minY, other.minY))
        return ix * iy
    }

    public func approximatelyEqual(to other: ScreenRect, tolerance: Double = 1.0) -> Bool {
        abs(x - other.x) <= tolerance
            && abs(y - other.y) <= tolerance
            && abs(width - other.width) <= tolerance
            && abs(height - other.height) <= tolerance
    }
}

/// Connected display geometry in AX global top-left logical points.
public struct DisplayInfo: Codable, Equatable, Sendable, Hashable {
    public let displayId: UInt32
    public let name: String
    public let frame: ScreenRect
    public let visibleFrame: ScreenRect
    public let scale: Double
    public let primary: Bool

    enum CodingKeys: String, CodingKey {
        case displayId = "display_id"
        case name
        case frame
        case visibleFrame = "visible_frame"
        case scale
        case primary
    }

    public init(
        displayId: UInt32,
        name: String,
        frame: ScreenRect,
        visibleFrame: ScreenRect,
        scale: Double = 2.0,
        primary: Bool = false
    ) {
        self.displayId = displayId
        self.name = name
        self.frame = frame
        self.visibleFrame = visibleFrame
        self.scale = scale
        self.primary = primary
    }
}

/// Window metadata and geometry in AX global top-left logical points.
public struct WindowInfo: Codable, Equatable, Sendable, Hashable {
    public let windowId: UInt32
    public let pid: Int32
    public let app: String
    public let title: String
    public let bounds: ScreenRect
    public let screenId: UInt32?
    public let focused: Bool
    public let minSize: ScreenSize?
    public let resizable: Bool

    enum CodingKeys: String, CodingKey {
        case windowId = "window_id"
        case pid
        case app
        case title
        case bounds
        case screenId = "screen_id"
        case focused
        case minSize = "min_size"
        case resizable
    }

    public init(
        windowId: UInt32,
        pid: Int32,
        app: String,
        title: String,
        bounds: ScreenRect,
        screenId: UInt32? = nil,
        focused: Bool = false,
        minSize: ScreenSize? = nil,
        resizable: Bool = true
    ) {
        self.windowId = windowId
        self.pid = pid
        self.app = app
        self.title = title
        self.bounds = bounds
        self.screenId = screenId
        self.focused = focused
        self.minSize = minSize
        self.resizable = resizable
    }
}

/// Pure, display-blind window geometry math for `OwoFrameCore`.
public enum FrameGeometry {
    /// Converts a rectangle from AppKit global bottom-left coordinates into AX global top-left coordinates.
    /// `axY = primaryScreenHeight - (rect.y + rect.height)`
    public static func appKitRectToAXRect(_ rect: ScreenRect, primaryScreenHeight: Double) -> ScreenRect {
        ScreenRect(
            x: rect.x,
            y: primaryScreenHeight - (rect.y + rect.height),
            width: rect.width,
            height: rect.height
        )
    }

    /// Converts a rectangle from AX global top-left coordinates back into AppKit global bottom-left coordinates.
    public static func axRectToAppKitRect(_ rect: ScreenRect, primaryScreenHeight: Double) -> ScreenRect {
        ScreenRect(
            x: rect.x,
            y: primaryScreenHeight - (rect.y + rect.height),
            width: rect.width,
            height: rect.height
        )
    }

    /// Computes the exact target AX frame for `zone` inside `visibleFrame` with 0 px gaps,
    /// non-overlapping integer splits on odd-pixel dimensions, and min-size clamping.
    public static func targetFrame(
        zone: SnapZone,
        visibleFrame: ScreenRect,
        minSize: ScreenSize? = nil
    ) -> ScreenRect {
        let baseX = visibleFrame.x
        let baseY = visibleFrame.y
        let totalW = max(1.0, visibleFrame.width)
        let totalH = max(1.0, visibleFrame.height)

        let leftW = floor(totalW / 2.0)
        let rightW = totalW - leftW
        let topH = floor(totalH / 2.0)
        let bottomH = totalH - topH

        let raw: ScreenRect
        switch zone {
        case .left:
            raw = ScreenRect(x: baseX, y: baseY, width: leftW, height: totalH)
        case .right:
            raw = ScreenRect(x: baseX + leftW, y: baseY, width: rightW, height: totalH)
        case .top:
            raw = ScreenRect(x: baseX, y: baseY, width: totalW, height: topH)
        case .bottom:
            raw = ScreenRect(x: baseX, y: baseY + topH, width: totalW, height: bottomH)
        case .maximize:
            raw = ScreenRect(x: baseX, y: baseY, width: totalW, height: totalH)
        }

        guard let minSize, minSize.isFiniteAndPositive else {
            return raw
        }

        let clampedW = min(totalW, max(raw.width, minSize.width))
        let clampedH = min(totalH, max(raw.height, minSize.height))

        var clampedX: Double
        var clampedY: Double

        switch zone {
        case .right:
            clampedX = visibleFrame.maxX - clampedW
            clampedY = raw.y
        case .bottom:
            clampedX = raw.x
            clampedY = visibleFrame.maxY - clampedH
        case .left, .top, .maximize:
            clampedX = raw.x
            clampedY = raw.y
        }

        let maxAllowedX = max(baseX, visibleFrame.maxX - clampedW)
        let maxAllowedY = max(baseY, visibleFrame.maxY - clampedH)
        clampedX = min(max(clampedX, baseX), maxAllowedX)
        clampedY = min(max(clampedY, baseY), maxAllowedY)

        return ScreenRect(x: clampedX, y: clampedY, width: clampedW, height: clampedH)
    }

    /// Computes a corrected AX origin when a character-grid window (e.g. Ghostty, Terminal, iTerm2)
    /// rounds its settled size down, keeping `right`/`bottom` edges flush with `visibleFrame`.
    /// Returns `nil` if the settled origin is already within 0.5 pt of the aligned edge.
    public static func alignSettledOrigin(
        zone: SnapZone,
        requested: ScreenRect,
        settled: ScreenRect,
        visibleFrame: ScreenRect
    ) -> ScreenPoint? {
        guard settled.isFiniteAndValid, visibleFrame.isFiniteAndValid else {
            return nil
        }

        var desiredX = settled.x
        var desiredY = settled.y

        switch zone {
        case .left:
            desiredX = visibleFrame.x
            desiredY = visibleFrame.y
        case .right:
            desiredX = max(visibleFrame.x, visibleFrame.maxX - settled.width)
            desiredY = visibleFrame.y
        case .top:
            desiredX = visibleFrame.x
            desiredY = visibleFrame.y
        case .bottom:
            desiredX = visibleFrame.x
            desiredY = max(visibleFrame.y, visibleFrame.maxY - settled.height)
        case .maximize:
            desiredX = min(max(requested.x, visibleFrame.x), max(visibleFrame.x, visibleFrame.maxX - settled.width))
            desiredY = min(max(requested.y, visibleFrame.y), max(visibleFrame.y, visibleFrame.maxY - settled.height))
        }

        if abs(desiredX - settled.x) > 0.5 || abs(desiredY - settled.y) > 0.5 {
            return ScreenPoint(x: desiredX, y: desiredY)
        }
        return nil
    }

    /// Maps a pixel coordinate `(pixelX, pixelY)` inside a captured image of size
    /// `(imageWidth, imageHeight)` back into global AX logical points for `boundsPoints`.
    public static func mapImagePixelToGlobalPoint(
        pixelX: Double,
        pixelY: Double,
        boundsPoints: ScreenRect,
        imageWidth: Int,
        imageHeight: Int
    ) -> ScreenPoint {
        guard imageWidth > 0, imageHeight > 0 else {
            return ScreenPoint(x: boundsPoints.x, y: boundsPoints.y)
        }
        let x = boundsPoints.x + (pixelX / Double(imageWidth)) * boundsPoints.width
        let y = boundsPoints.y + (pixelY / Double(imageHeight)) * boundsPoints.height
        return ScreenPoint(x: x, y: y)
    }

    /// Selects the display that contains the largest portion of `rect` (or nearest display center if offscreen).
    public static func displayContaining(rect: ScreenRect, displays: [DisplayInfo]) -> DisplayInfo? {
        guard !displays.isEmpty else { return nil }
        if let bestOverlap = displays
            .map({ ($0, rect.intersectionArea(with: $0.frame)) })
            .filter({ $0.1 > 0 })
            .max(by: { lhs, rhs in
                if lhs.1 == rhs.1 { return !lhs.0.primary && rhs.0.primary }
                return lhs.1 < rhs.1
            })?.0
        {
            return bestOverlap
        }
        // Fallback: display with closest center point.
        return displays.min { lhs, rhs in
            let ld = hypot(rect.midX - lhs.frame.midX, rect.midY - lhs.frame.midY)
            let rd = hypot(rect.midX - rhs.frame.midX, rect.midY - rhs.frame.midY)
            if ld == rd { return lhs.primary && !rhs.primary }
            return ld < rd
        }
    }
}
