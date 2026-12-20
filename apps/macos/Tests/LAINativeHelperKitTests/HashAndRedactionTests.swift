import CoreGraphics
import Foundation
import Testing
@testable import LAINativeHelperKit

@Suite("Difference hash")
struct DifferenceHashTests {
    private func gradient(_ shift: CGFloat = 0, width: Int = 640, height: Int = 400) -> CGImage {
        makeImage(width: width, height: height) { context in
            for x in stride(from: 0, to: width, by: 8) {
                let v = (sin(CGFloat(x) / 60 + shift) + 1) / 2
                context.setFillColor(CGColor(red: v, green: v, blue: v, alpha: 1))
                context.fill(CGRect(x: x, y: 0, width: 8, height: height))
            }
        }
    }

    @Test func sameFrameSameHash() throws {
        let a = try #require(DifferenceHash.hash(gradient()))
        let b = try #require(DifferenceHash.hash(gradient()))
        #expect(a == b)
        #expect(DifferenceHash.hex(a).count == 16)
        #expect(DifferenceHash.parse(DifferenceHash.hex(a)) == a)
    }

    @Test func aSmallChangeStaysWithinTheUnchangedDistance() throws {
        let base = gradient()
        let a = try #require(DifferenceHash.hash(base))
        // a blinking cursor-sized mark
        let marked = makeImage(width: 640, height: 400) { context in
            context.draw(base, in: CGRect(x: 0, y: 0, width: 640, height: 400))
            context.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
            context.fill(CGRect(x: 300, y: 200, width: 2, height: 14))
        }
        let b = try #require(DifferenceHash.hash(marked))
        #expect(DifferenceHash.distance(a, b) <= 4)
    }

    @Test func aDifferentScreenIsFarAway() throws {
        let a = try #require(DifferenceHash.hash(gradient()))
        let b = try #require(DifferenceHash.hash(gradient(2.5)))
        #expect(DifferenceHash.distance(a, b) > 4)
        let text1 = try #require(DifferenceHash.hash(renderText(["Inbox", "Meeting at 3 PM"])))
        let text2 = try #require(DifferenceHash.hash(renderText(["Settings", "General  Privacy  Display"])))
        #expect(text1 != text2)
    }

    @Test func parseRejectsMalformedHashes() {
        #expect(DifferenceHash.parse("abc") == nil)
        #expect(DifferenceHash.parse("zzzzzzzzzzzzzzzz") == nil)
    }
}

@Suite("Password field redaction")
struct RedactorTests {
    @Test func globalRectsMapToPixelsOnTheRightDisplay() {
        // a second display to the right of the main one, captured at 2x
        let display = CGRect(x: 1440, y: 0, width: 1920, height: 1080)
        let rect = CGRect(x: 1540, y: 100, width: 200, height: 30)
        let pixels = Redactor.pixelRect(for: rect, displayFrame: display, imageWidth: 3840, imageHeight: 2160)
        #expect(pixels == CGRect(x: 192, y: 192, width: 416, height: 76))  // padded by 4 pt each side
        #expect(Redactor.pixelRect(for: CGRect(x: 0, y: 0, width: 50, height: 50), displayFrame: display,
                                   imageWidth: 3840, imageHeight: 2160) == nil)
    }

    @Test func blackOutFillsTheFieldAndCountsIt() throws {
        let image = renderText(["Password: hunter2-secret"], pointSize: 22, scale: 1)
        let frame = CGRect(x: 0, y: 0, width: image.width, height: image.height)
        let field = CGRect(x: 10, y: 10, width: 400, height: 40)
        let (out, count) = try #require(Redactor.blackOut(image, rects: [field, CGRect(x: -500, y: -500, width: 10, height: 10)],
                                                          displayFrame: frame))
        #expect(count == 1)
        // sample the middle of the field: black
        let data = try #require(out.dataProvider?.data as Data?)
        let bpr = out.bytesPerRow
        let x = 200, y = 30
        let offset = y * bpr + x * (out.bitsPerPixel / 8)
        #expect(data[offset] == 0 && data[offset + 1] == 0 && data[offset + 2] == 0)
        // nothing to black out: the same image
        let (same, none) = try #require(Redactor.blackOut(image, rects: [], displayFrame: frame))
        #expect(none == 0 && same === image)
    }

    @Test func redactedTextIsNotReadable() async throws {
        let image = renderText(["Account: neul", "Password: hunter2secret"], pointSize: 24, scale: 2)
        // the second line, in points (the image is 2x)
        let points = CGRect(x: 0, y: 0, width: image.width / 2, height: image.height / 2)
        let field = CGRect(x: 0, y: 20 + 48, width: 1100, height: 48)
        let (out, _) = try #require(Redactor.blackOut(image, rects: [field], displayFrame: points))
        let text = try await VisionTextRecognizer().text(in: out, maxChars: 1000)
        #expect(!text.contains("hunter2"), "\(text)")
        #expect(text.contains("neul"), "\(text)")
    }
}
