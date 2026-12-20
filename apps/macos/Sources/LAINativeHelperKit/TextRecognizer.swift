import CoreGraphics
import Foundation
import Vision

/// On-device OCR with Vision (`VNRecognizeTextRequest`, accurate level, Korean and English).
/// Lines come back top to bottom, words left to right.
public protocol TextRecognizing: Sendable {
    func text(in image: CGImage, maxChars: Int) async throws -> String
}

public struct VisionTextRecognizer: TextRecognizing {
    public var languages: [String]
    public init(languages: [String] = ["ko-KR", "en-US"]) { self.languages = languages }

    public func text(in image: CGImage, maxChars: Int) async throws -> String {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.usesLanguageCorrection = true
        request.revision = VNRecognizeTextRequestRevision3
        request.recognitionLanguages = languages
        let handler = VNImageRequestHandler(cgImage: image, options: [:])
        do {
            try handler.perform([request])
        } catch {
            throw HelperError("ocr_failed", "text recognition failed: \(error.localizedDescription)")
        }
        let pieces: [OCRPiece] = (request.results ?? []).compactMap { observation in
            guard let candidate = observation.topCandidates(1).first else { return nil }
            return OCRPiece(text: candidate.string, box: observation.boundingBox)
        }
        return String(Self.layout(pieces).prefix(maxChars))
    }

    /// Groups recognized pieces into lines (Vision boxes are normalized, origin bottom-left).
    public static func layout(_ pieces: [OCRPiece]) -> String {
        let sorted = pieces.sorted { $0.box.midY > $1.box.midY }
        var lines: [[OCRPiece]] = []
        for piece in sorted {
            if let last = lines.last?.first,
               abs(last.box.midY - piece.box.midY) < min(last.box.height, piece.box.height) * 0.5 {
                lines[lines.count - 1].append(piece)
            } else {
                lines.append([piece])
            }
        }
        return lines.map { line in
            line.sorted { $0.box.minX < $1.box.minX }.map(\.text).joined(separator: " ")
        }.joined(separator: "\n")
    }
}

public struct OCRPiece: Sendable, Equatable {
    public var text: String
    public var box: CGRect
    public init(text: String, box: CGRect) { self.text = text; self.box = box }
}
