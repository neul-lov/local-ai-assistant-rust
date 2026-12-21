import CoreGraphics
import Foundation

/// 64-bit difference hash ("dHash") of a picture: the picture is reduced to 9×8 gray pixels and
/// each bit says whether a pixel is brighter than its right neighbour. Similar pictures differ in
/// few bits; the core treats ≤ 4 differing bits as "unchanged" and skips OCR.
public enum DifferenceHash {
    public static func hash(_ image: CGImage) -> UInt64? {
        // Draw at 8× the hash grid, then average each 8×8 block exactly. Scaling a mostly white
        // screen straight to 9×8 rounds thin text away (every cell becomes the same 8-bit gray,
        // so different screens of text got the same hash); block sums keep that signal.
        let width = 9, height = 8, factor = 8
        let sampleWidth = width * factor, sampleHeight = height * factor
        var pixels = [UInt8](repeating: 0, count: sampleWidth * sampleHeight)
        let drawn: Bool = pixels.withUnsafeMutableBytes { buffer in
            guard let context = CGContext(
                data: buffer.baseAddress, width: sampleWidth, height: sampleHeight, bitsPerComponent: 8,
                bytesPerRow: sampleWidth, space: CGColorSpaceCreateDeviceGray(),
                bitmapInfo: CGImageAlphaInfo.none.rawValue
            ) else { return false }
            context.interpolationQuality = .high
            context.draw(image, in: CGRect(x: 0, y: 0, width: sampleWidth, height: sampleHeight))
            return true
        }
        guard drawn else { return nil }
        var cells = [Int](repeating: 0, count: width * height)
        for y in 0..<sampleHeight {
            for x in 0..<sampleWidth {
                cells[(y / factor) * width + x / factor] += Int(pixels[y * sampleWidth + x])
            }
        }
        var bits: UInt64 = 0
        for row in 0..<height {
            for column in 0..<(width - 1) {
                bits <<= 1
                if cells[row * width + column] > cells[row * width + column + 1] { bits |= 1 }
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
