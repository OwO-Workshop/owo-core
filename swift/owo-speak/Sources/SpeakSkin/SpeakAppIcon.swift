import AppKit
import CoreGraphics
import Foundation

/// Resolves the official OwO Workshop macOS application icon (`AppIcon.icns`) for `NSApp.applicationIconImage`.
///
/// Loads `AppIcon.icns` from the app bundle when running inside `OwO Speak.app`, and falls back to
/// a programmatic render of the exact official pixel-head badge during raw CLI/dev launches so
/// macOS never displays the generic green `exec` Unix binary icon.
public enum SpeakAppIcon {
    public static let defaultFallbackSize = NSSize(width: 512, height: 512)

    public static func resolveApplicationIcon(bundle: Bundle = .main) -> NSImage {
        if let url = bundle.url(forResource: "AppIcon", withExtension: "icns"),
           let bundled = NSImage(contentsOf: url),
           bundled.size.width > 0,
           bundled.size.height > 0 {
            bundled.isTemplate = false
            return bundled
        }
        return renderOfficialFallbackIcon()
    }

    public static func renderOfficialFallbackIcon(size: NSSize = defaultFallbackSize) -> NSImage {
        let width = max(16, Int(size.width.rounded()))
        let height = max(16, Int(size.height.rounded()))
        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let rep = NSBitmapImageRep(
                  bitmapDataPlanes: nil,
                  pixelsWide: width,
                  pixelsHigh: height,
                  bitsPerSample: 8,
                  samplesPerPixel: 4,
                  hasAlpha: true,
                  isPlanar: false,
                  colorSpaceName: .deviceRGB,
                  bytesPerRow: width * 4,
                  bitsPerPixel: 32
              ),
              let ctx = CGContext(
                  data: rep.bitmapData,
                  width: width,
                  height: height,
                  bitsPerComponent: 8,
                  bytesPerRow: rep.bytesPerRow,
                  space: colorSpace,
                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              )
        else {
            return NSImage(size: size)
        }

        // Flip to top-left origin and map the 1024x1024 official spec coordinate space onto the target bitmap.
        ctx.translateBy(x: 0, y: CGFloat(height))
        ctx.scaleBy(x: CGFloat(width) / 1024.0, y: -CGFloat(height) / 1024.0)

        func srgb(_ r: Int, _ g: Int, _ b: Int) -> CGColor {
            CGColor(
                colorSpace: colorSpace,
                components: [CGFloat(r) / 255.0, CGFloat(g) / 255.0, CGFloat(b) / 255.0, 1.0]
            ) ?? CGColor(gray: 0, alpha: 1)
        }

        ctx.setShouldAntialias(true)
        let tileRect = CGRect(x: 100, y: 100, width: 824, height: 824)
        let tilePath = CGPath(roundedRect: tileRect, cornerWidth: 185, cornerHeight: 185, transform: nil)
        ctx.setFillColor(srgb(0x14, 0x19, 0x23))
        ctx.addPath(tilePath)
        ctx.fillPath()

        let strokeRect = tileRect.insetBy(dx: 7, dy: 7)
        let strokePath = CGPath(roundedRect: strokeRect, cornerWidth: 178, cornerHeight: 178, transform: nil)
        ctx.setStrokeColor(srgb(0x23, 0x2B, 0x3A))
        ctx.setLineWidth(14)
        ctx.addPath(strokePath)
        ctx.strokePath()

        // Pixel-art OwO head: 16x16 grid scaled by 32px per unit at origin (256, 256).
        ctx.setShouldAntialias(false)
        func fillGrid(_ gx: CGFloat, _ gy: CGFloat, _ gw: CGFloat, _ gh: CGFloat, color: CGColor) {
            ctx.setFillColor(color)
            ctx.fill(CGRect(x: 256 + gx * 32, y: 256 + gy * 32, width: gw * 32, height: gh * 32))
        }

        let silhouette = srgb(0xCB, 0xD5, 0xE1)
        let eyes = srgb(0x0F, 0x13, 0x1A)
        let mouth = srgb(0x7C, 0x8B, 0xA3)

        fillGrid(3, 3, 2, 2, color: silhouette)
        fillGrid(11, 3, 2, 2, color: silhouette)
        fillGrid(3, 5, 10, 8, color: silhouette)
        fillGrid(5, 7, 2, 2, color: eyes)
        fillGrid(9, 7, 2, 2, color: eyes)
        fillGrid(7, 10, 2, 1, color: mouth)

        let image = NSImage(size: NSSize(width: width, height: height))
        image.addRepresentation(rep)
        image.isTemplate = false
        return image
    }
}
