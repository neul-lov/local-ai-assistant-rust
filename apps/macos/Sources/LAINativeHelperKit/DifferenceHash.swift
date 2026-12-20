import CoreGraphics
import Foundation

/// 64-bit difference hash ("dHash") of a picture: the picture is reduced to 9×8 gray pixels and
/// each bit says whether a pixel is brighter than its right neighbour. Similar pictures differ in
/// few bits; the core treats ≤ 4 differing bits as "unchanged" and skips OCR.
public enum DifferenceHash {
    public static func hash(_ image: CGImage) -> UInt64? {
        let width = 9, height = 8
        var pixels = [UInt8](repeating: 0, count: width * height)
        let drawn: Bool = pixels.withUnsafeMutableBytes { buffer in
            guard let context = CGContext(
                data: buffer.baseAddress, width: width, height: height, bitsPerComponent: 8,
                bytesPerRow: width, space: CGColorSpaceCreateDeviceGray(),
                bitmapInfo: CGImageAlphaInfo.none.rawValue
            ) else { return false }
            context.interpolationQuality = .high
            context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
            return true
        }
        guard drawn else { return nil }
        var bits: UInt64 = 0
        for row in 0..<height {
            for column in 0..<(width - 1) {
                bits <<= 1
                if pixels[row * width + column] > pixels[row * width + column + 1] { bits |= 1 }
            }
        }
        return bits
    }

    /// 16 lowercase hex digits.
    public static func hex(_ value: UInt64) -> String { String(format: "%016llx", value) }

    public static func parse(_ text: String) -> UInt64? {
        text.count == 16 ? UInt64(text, radix: 16) : nil
    }

    public static func distance(_ a: UInt64, _ b: UInt64) -> Int { (a ^ b).nonzeroBitCount }
}
