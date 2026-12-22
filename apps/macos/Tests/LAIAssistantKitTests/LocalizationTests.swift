import Foundation
@testable import LAIAssistantKit
import Testing

@Suite struct LocalizationTests {
    private static let sources = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .appendingPathComponent("Sources")

    private func places(_ text: String) -> Set<String> {
        Set(text.matches(of: /\{\d\}/).map { String($0.output) })
    }

    @Test func everyTranslationKeepsItsPlaces() {
        for (english, korean) in KoreanText.table { #expect(places(english) == places(korean), "\(english)") }
        for (english, korean) in KoreanText.core { #expect(places(english) == places(korean), "\(english)") }
    }

    /// Every plain `L("…")` in the sources has a Korean entry (interpolated ones: by their first words).
    @Test func everyInterfaceTextHasKorean() throws {
        let files = try #require(FileManager.default.enumerator(at: Self.sources, includingPropertiesForKeys: nil))
        let starts = KoreanText.table.keys
        var checked = 0
        for case let file as URL in files where file.pathExtension == "swift" && file.lastPathComponent != "Localization.swift" && file.lastPathComponent != "KoreanText.swift" {
            let code = try String(contentsOf: file, encoding: .utf8)
            for match in code.matches(of: /\bL\("(?!"")((?:[^"\\\n]|\\[n"\\])*)("|\\\()/) {
                let text = String(match.output.1).replacingOccurrences(of: "\\n", with: "\n")
                    .replacingOccurrences(of: "\\\"", with: "\"").replacingOccurrences(of: "\\\\", with: "\\")
                if match.output.2 == "\"" {
                    #expect(KoreanText.table[text] != nil, "no Korean for “\(text)” in \(file.lastPathComponent)")
                } else {
                    #expect(starts.contains { $0.hasPrefix(text + "{1}") }, "no Korean for “\(text)…” in \(file.lastPathComponent)")
                }
                checked += 1
            }
        }
        #expect(checked > 500)
    }

    @Test func argumentsFillTheirPlacesOnce() {
        let message: LocalizedMessage = "\(3) of \("{1}")"
        #expect(message.key == "{1} of {2}")
        #expect(message.fill("{2} 중 {1}개") == "{1} 중 3개")
    }

    @Test func systemChoiceFollowsTheFirstLanguageTheAppSpeaks() {
        #expect(LanguageSetting.system.isKorean(preferred: ["ja-JP", "ko-KR", "en-US"]))
        #expect(!LanguageSetting.system.isKorean(preferred: ["en-US", "ko-KR"]))
        #expect(!LanguageSetting.system.isKorean(preferred: ["ja-JP"]))
        #expect(LanguageSetting.korean.isKorean(preferred: ["en-US"]))
        #expect(!LanguageSetting.english.isKorean(preferred: ["ko-KR"]))
    }

    @Test func corePatternsMatchWholeMessages() throws {
        let english = "An agent task wants to use your signed-in GitHub account in its browser. It can then read what your account can see there. It never gets your password."
        let pattern = try #require(KoreanText.corePatterns.first { $0.regex.firstMatch(in: english, range: NSRange(english.startIndex..., in: english)) != nil })
        #expect(pattern.korean.contains("로그인된 {1} 계정"))
    }

    @Test func theChoiceIsStored() throws {
        guard ProcessInfo.processInfo.environment["LAI_LANGUAGE"] == nil else { return }
        let name = "localization-tests-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: name))
        defer { defaults.removePersistentDomain(forName: name) }
        let first = Localization(defaults: defaults)
        #expect(first.setting == .system)
        first.setting = .korean
        #expect(first.isKorean)
        #expect(Localization(defaults: defaults).setting == .korean)
    }
}
