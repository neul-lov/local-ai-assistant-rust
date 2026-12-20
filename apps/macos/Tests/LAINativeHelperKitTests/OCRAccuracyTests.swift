import CoreGraphics
import Foundation
import Testing
@testable import LAINativeHelperKit

// OCR accuracy of the real Vision recognizer on rendered text (no Screen Recording permission
// needed: the frames are drawn in memory). Character accuracy = 1 - edit distance / length,
// whitespace ignored.

@Suite("Vision OCR accuracy")
struct OCRAccuracyTests {
    @Test func englishUIText() async throws {
        let lines = [
            "Quarterly report draft - revenue up 12% over Q3",
            "Meeting with design team at 3:30 PM in Room 4B",
            "Reply to invoice #20481 before Friday",
        ]
        let text = try await VisionTextRecognizer().text(in: renderText(lines), maxChars: 20_000)
        let accuracy = characterAccuracy(expected: lines.joined(separator: "\n"), actual: text)
        #expect(accuracy >= 0.95, "accuracy \(accuracy): \(text)")
        // line order is kept (top to bottom)
        let first = try #require(text.range(of: "Quarterly"))
        let last = try #require(text.range(of: "invoice"))
        #expect(first.lowerBound < last.lowerBound)
    }

    @Test func koreanUIText() async throws {
        let lines = [
            "오늘 오후 3시 디자인 팀 회의",
            "분기 보고서 초안을 금요일까지 검토해 주세요",
            "설정 > 개인정보 보호 및 보안 > 화면 기록",
        ]
        let text = try await VisionTextRecognizer().text(in: renderText(lines), maxChars: 20_000)
        let accuracy = characterAccuracy(expected: lines.joined(separator: "\n"), actual: text)
        #expect(accuracy >= 0.90, "accuracy \(accuracy): \(text)")
    }

    @Test func mixedColumnsKeepReadingOrder() async throws {
        let text = try await VisionTextRecognizer().text(in: renderText(["Name        Status", "Alpha       Done", "Beta        Pending"]),
                                                         maxChars: 20_000)
        let lines = text.split(separator: "\n").map(String.init)
        #expect(lines.count == 3, "\(text)")
        #expect(lines.last?.contains("Pending") == true, "\(text)")
    }

    @Test func outputIsCappedAtMaxChars() async throws {
        let text = try await VisionTextRecognizer().text(in: renderText(["A fairly long line of text for the cap"]), maxChars: 10)
        #expect(text.count <= 10)
    }

    @Test func layoutGroupsPiecesIntoLines() {
        let pieces = [
            OCRPiece(text: "world", box: CGRect(x: 0.5, y: 0.8, width: 0.2, height: 0.05)),
            OCRPiece(text: "Hello", box: CGRect(x: 0.1, y: 0.81, width: 0.2, height: 0.05)),
            OCRPiece(text: "second", box: CGRect(x: 0.1, y: 0.6, width: 0.2, height: 0.05)),
        ]
        #expect(VisionTextRecognizer.layout(pieces) == "Hello world\nsecond")
    }
}
