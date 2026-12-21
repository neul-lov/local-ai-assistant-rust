import Foundation
import Testing
@testable import LAINativeHelperKit

// The Notes template's escaping (Phase 7 review fix): the title and body must stay inside their
// AppleScript string literals whatever Unicode they hold. Escaping per Swift `Character` missed a
// quote followed by a combining mark or a zero-width joiner (one `Character`, not equal to `"`),
// which AppleScript still reads as a bare quote.

@Suite("Notes template escaping")
struct AutomationEscapeTests {
    /// Titles and bodies that tried to end the literal and run their own AppleScript.
    static let attacks: [String] = [
        "a\"\u{301} & (do shell script \"echo pwned\") & \"",
        "b\"\u{200D} & (do shell script \"echo pwned\") & \"",
        "c\\\u{301}\" & (do shell script \"echo pwned\") & \"",
        "d\r\n\" & (do shell script \"echo pwned\") & \"",
        "e\u{2028}\u{2029}\u{85}\u{0}\u{1B}\u{7F}\u{202E}\u{2066}",
        "plain 제목 \"quoted\" \\ back\\slash\ttab",
    ]

    /// Reads `escaped` the way AppleScript reads a string literal's contents: a backslash takes
    /// the next scalar, and a bare quote would end the literal.
    static func staysInside(_ escaped: String) -> Bool {
        var iterator = escaped.unicodeScalars.makeIterator()
        while let scalar = iterator.next() {
            if scalar == "\\" { _ = iterator.next(); continue }
            if scalar == "\"" { return false }
        }
        return true
    }

    @Test(arguments: attacks)
    func escapedTextNeverEndsTheLiteral(_ text: String) {
        let escaped = AutomationRules.escapeAppleScript(text)
        #expect(Self.staysInside(escaped), "\(escaped.unicodeScalars.map { String($0.value, radix: 16) })")
        #expect(!escaped.unicodeScalars.contains { $0.value == 0x202E || $0.value == 0 })
    }

    @Test(arguments: attacks)
    func theTemplateKeepsTitleAndBodyInsideTheirLiterals(_ text: String) {
        let script = AutomationRules.noteScript(title: text, body: text)
        // Exactly the template's own two literals (name and body) plus "Notes".
        var literals = 0
        var inside = false
        var iterator = script.unicodeScalars.makeIterator()
        while let scalar = iterator.next() {
            if inside && scalar == "\\" { _ = iterator.next(); continue }
            if scalar == "\"" { inside.toggle(); if inside { literals += 1 } }
        }
        #expect(!inside)
        #expect(literals == 3, "\(script)")
    }

    /// The real AppleScript parser: the escaped text comes back unchanged as one string and
    /// nothing in it runs (no Notes, no app: just `return "..."`).
    @MainActor
    @Test(arguments: attacks)
    func appleScriptReadsItBackAsOneString(_ text: String) throws {
        let escaped = AutomationRules.escapeAppleScript(text)
        let source = "return \"\(escaped)\""
        let script = try #require(NSAppleScript(source: source))
        var error: NSDictionary?
        let result = script.executeAndReturnError(&error)
        #expect(error == nil, "\(String(describing: error))")
        let expected = String(String.UnicodeScalarView(text.unicodeScalars.compactMap { scalar -> Unicode.Scalar? in
            switch scalar.value {
            case 0x2028, 0x2029, 0x85: return "\n"
            default: return AutomationRules.isDroppedInLiteral(scalar) && scalar != "\n" && scalar != "\r" && scalar != "\t" ? nil : scalar
            }
        }))
        let got = result.stringValue ?? ""
        #expect(got.precomposedStringWithCanonicalMapping.replacingOccurrences(of: "\r", with: "\n")
                == expected.precomposedStringWithCanonicalMapping.replacingOccurrences(of: "\r", with: "\n"))
        #expect(!got.isEmpty || text.isEmpty)
    }

    @Test func htmlEscapingWorksOnScalars() {
        let escaped = AutomationRules.escapeHTML("<\u{301}img src=x>&\u{301}\"")
        #expect(!escaped.unicodeScalars.contains("<"))
        #expect(!escaped.unicodeScalars.contains(">"))
        #expect(escaped.unicodeScalars.starts(with: "&lt;".unicodeScalars))
    }

    @Test func shortcutRunLimitIsClamped() {
        #expect(AutomationEngine.shortcutRunTimeout(nil) == AutomationEngine.shortcutTimeout)
        #expect(AutomationEngine.shortcutRunTimeout(12.5) == 12.5)
        #expect(AutomationEngine.shortcutRunTimeout(0.1) == 1)
        #expect(AutomationEngine.shortcutRunTimeout(500) == AutomationEngine.shortcutTimeout)
        #expect(AutomationEngine.shortcutRunTimeout(.nan) == AutomationEngine.shortcutTimeout)
    }
}
