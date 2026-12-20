import CoreGraphics
import Foundation

/// Blacks out rectangles of a captured display image before it is hashed or read.
public enum Redactor {
    /// `rects` are in global display coordinates (points, origin top-left of the main display, as
    /// Accessibility and the window list report them); `displayFrame` is the captured display in
    /// the same coordinates. Returns the image with those areas filled black (a little padded),
    /// and how many rectangles touched the display.
    public static func blackOut(_ image: CGImage, rects: [CGRect], displayFrame: CGRect) -> (CGImage, Int)? {
        let pixelRects = rects.compactMap { pixelRect(for: $0, displayFrame: displayFrame,
                                                     imageWidth: image.width, imageHeight: image.height) }
        guard !pixelRects.isEmpty else { return (image, 0) }
        guard let context = CGContext(
            data: nil, width: image.width, height: image.height, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return nil }
        let full = CGRect(x: 0, y: 0, width: image.width, height: image.height)
        context.draw(image, in: full)
        context.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
        for rect in pixelRects {
            // CGContext's origin is bottom-left; pixel rects are top-left.
            context.fill(CGRect(x: rect.minX, y: CGFloat(image.height) - rect.maxY, width: rect.width, height: rect.height))
        }
        guard let out = context.makeImage() else { return nil }
        return (out, pixelRects.count)
    }

    /// The rectangle in image pixels (top-left origin), padded by 4 points, clipped to the image;
    /// nil when it does not touch the display.
    public static func pixelRect(for rect: CGRect, displayFrame: CGRect, imageWidth: Int, imageHeight: Int) -> CGRect? {
        guard displayFrame.width > 0, displayFrame.height > 0 else { return nil }
        let padded = rect.insetBy(dx: -4, dy: -4)
        guard padded.intersects(displayFrame) else { return nil }
        let local = padded.intersection(displayFrame).offsetBy(dx: -displayFrame.minX, dy: -displayFrame.minY)
        let sx = CGFloat(imageWidth) / displayFrame.width
        let sy = CGFloat(imageHeight) / displayFrame.height
        let scaled = CGRect(x: local.minX * sx, y: local.minY * sy, width: local.width * sx, height: local.height * sy)
        let clipped = scaled.intersection(CGRect(x: 0, y: 0, width: imageWidth, height: imageHeight)).integral
        return clipped.isEmpty ? nil : clipped
    }
}
