import AppKit
import CoreGraphics
import Foundation

/// Resolves the official OwO Workshop macOS application icon for `NSApp.applicationIconImage`.
///
/// Loads `AppIcon.icns` from the app bundle when running inside `OwO Macros.app`, and falls back
/// to a programmatic `NSImage` of the exact Apple-HIG rounded tile + 16x16 pixel-art OwO head
/// when launched directly as a raw CLI/dev executable outside a `.app` bundle.
@MainActor
public enum MacrosAppIcon {
    public static let fallbackSize = NSSize(width: 512, height: 512)

    public static func resolveApplicationIcon(bundle: Bundle = .main) -> NSImage {
        if let url = bundle.url(forResource: "AppIcon", withExtension: "icns"),
           let image = NSImage(contentsOf: url),
           image.isValid,
           image.size.width > 0,
           image.size.height > 0 {
            image.isTemplate = false
            return image
        }
        return renderFallbackIcon()
    }

    public static func renderFallbackIcon(size: NSSize = fallbackSize) -> NSImage {
        let image = NSImage(size: size, flipped: true) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }

            let sx = rect.width / 1024.0
            let sy = rect.height / 1024.0

            // Outer 824x824 rounded square (x=100..924, y=100..924, r=185) with 14px inner stroke (#232b3a)
            // and dark slate fill (#141923).
            ctx.setShouldAntialias(true)
            let outerRect = CGRect(x: 100 * sx, y: 100 * sy, width: 824 * sx, height: 824 * sy)
            let outerPath = CGPath(
                roundedRect: outerRect,
                cornerWidth: 185 * sx,
                cornerHeight: 185 * sy,
                transform: nil
            )
            ctx.setFillColor(srgb(0x23, 0x2B, 0x3A))
            ctx.addPath(outerPath)
            ctx.fillPath()

            let innerRect = CGRect(x: 114 * sx, y: 114 * sy, width: 796 * sx, height: 796 * sy)
            let innerPath = CGPath(
                roundedRect: innerRect,
                cornerWidth: 171 * sx,
                cornerHeight: 171 * sy,
                transform: nil
            )
            ctx.setFillColor(srgb(0x14, 0x19, 0x23))
            ctx.addPath(innerPath)
            ctx.fillPath()

            // Centered 16x16 pixel-art OwO head scaled by 32px/unit at origin (256, 256).
            ctx.setShouldAntialias(false)
            func fillGrid(_ gx: CGFloat, _ gy: CGFloat, _ gw: CGFloat, _ gh: CGFloat, _ color: CGColor) {
                ctx.setFillColor(color)
                ctx.fill(CGRect(
                    x: (256.0 + gx * 32.0) * sx,
                    y: (256.0 + gy * 32.0) * sy,
                    width: (gw * 32.0) * sx,
                    height: (gh * 32.0) * sy
                ))
            }

            let silhouette = srgb(0xCB, 0xD5, 0xE1)
            fillGrid(3, 3, 2, 2, silhouette)   // left ear
            fillGrid(11, 3, 2, 2, silhouette)  // right ear
            fillGrid(3, 5, 10, 8, silhouette)  // head body

            let eyes = srgb(0x0F, 0x13, 0x1A)
            fillGrid(5, 7, 2, 2, eyes)         // left eye
            fillGrid(9, 7, 2, 2, eyes)         // right eye

            let mouth = srgb(0x7C, 0x8B, 0xA3)
            fillGrid(7, 10, 2, 1, mouth)       // calm mouth

            return true
        }
        image.isTemplate = false
        return image
    }

    private static func srgb(_ r: Int, _ g: Int, _ b: Int) -> CGColor {
        NSColor(
            srgbRed: CGFloat(r) / 255.0,
            green: CGFloat(g) / 255.0,
            blue: CGFloat(b) / 255.0,
            alpha: 1.0
        ).cgColor
    }
}
