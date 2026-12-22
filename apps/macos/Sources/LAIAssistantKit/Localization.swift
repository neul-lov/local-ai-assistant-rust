import Foundation
import Observation

// The app's own language: chosen in Settings › Appearance, independent of macOS, and switched at
// once in every open window (views read `Localization.shared` through `L(...)`, so they re-render).

public enum LanguageSetting: String, CaseIterable, Sendable {
    case system, korean = "ko", english = "en"

    public static let defaultsKey = "ui.language"

    /// Each language is named in itself, so it can be found whatever the app shows now.
    public var label: String {
        switch self {
        case .system: L("Same as macOS")
        case .korean: "한국어"
        case .english: "English"
        }
    }

    /// `true`: show Korean. The system choice follows the first macOS language the app speaks.
    func isKorean(preferred: [String] = Locale.preferredLanguages) -> Bool {
        switch self {
        case .korean: true
        case .english: false
        case .system: preferred.lazy.compactMap { id -> Bool? in
                id.hasPrefix("ko") ? true : id.hasPrefix("en") ? false : nil
            }.first ?? false
        }
    }
}

public final class Localization: Observable, @unchecked Sendable {
    public static let shared = Localization()

    private let registrar = ObservationRegistrar()
    private let lock = NSLock()
    private var stored: LanguageSetting
    private var korean: Bool
    private let defaults: UserDefaults

    public init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        // LAI_LANGUAGE (ko / en) wins, for tests and screenshots.
        let forced = ProcessInfo.processInfo.environment["LAI_LANGUAGE"]
        let choice = (forced ?? defaults.string(forKey: LanguageSetting.defaultsKey)).flatMap(LanguageSetting.init(rawValue:)) ?? .system
        stored = choice
        korean = choice.isKorean()
    }

    public var setting: LanguageSetting {
        get {
            registrar.access(self, keyPath: \.setting)
            return lock.withLock { stored }
        }
        set {
            registrar.withMutation(of: self, keyPath: \.setting) {
                lock.withLock {
                    stored = newValue
                    korean = newValue.isKorean()
                }
            }
            defaults.set(newValue.rawValue, forKey: LanguageSetting.defaultsKey)
        }
    }

    public var isKorean: Bool {
        registrar.access(self, keyPath: \.setting)
        return lock.withLock { korean }
    }

    /// For dates and times, so they match the language of the text around them.
    public var locale: Locale {
        guard setting != .system else { return .autoupdatingCurrent }
        var parts = Locale.Components(locale: .current)
        parts.languageComponents = Locale.Language.Components(identifier: isKorean ? "ko" : "en")
        return Locale(components: parts)
    }

    /// `key` in the current language. Unknown keys stay English.
    public func text(_ key: String) -> String {
        isKorean ? KoreanText.table[key] ?? key : key
    }
}

/// Interface text in the app's language: `L("Loading \(name)…")` looks up `Loading {1}…`.
public func L(_ message: LocalizedMessage) -> String {
    message.fill(Localization.shared.text(message.key))
}

public struct LocalizedMessage: ExpressibleByStringInterpolation, Sendable {
    public let key: String
    let arguments: [String]

    public init(stringLiteral value: String) {
        key = value
        arguments = []
    }

    public init(stringInterpolation: StringInterpolation) {
        key = stringInterpolation.key
        arguments = stringInterpolation.arguments
    }

    public struct StringInterpolation: StringInterpolationProtocol {
        var key = ""
        var arguments: [String] = []
        public init(literalCapacity: Int, interpolationCount: Int) {}
        public mutating func appendLiteral(_ literal: String) { key += literal }
        public mutating func appendInterpolation<T>(_ value: T) {
            arguments.append(String(describing: value))
            key += "{\(arguments.count)}"
        }
    }

    func fill(_ template: String) -> String { Self.fill(template, arguments) }

    /// Replaces `{1}`, `{2}`, … in one pass, so text inside an argument is never read as a place.
    static func fill(_ template: String, _ arguments: [String]) -> String {
        guard !arguments.isEmpty else { return template }
        var out = ""
        var rest = Substring(template)
        while let open = rest.firstIndex(of: "{") {
            out += rest[..<open]
            let tail = rest[rest.index(after: open)...]
            if let close = tail.firstIndex(of: "}"), let n = Int(tail[..<close]), arguments.indices.contains(n - 1) {
                out += arguments[n - 1]
                rest = tail[tail.index(after: close)...]
            } else {
                out += "{"
                rest = tail
            }
        }
        return out + rest
    }
}

/// Text the core wrote in English (messages, titles, approval requests): shown in Korean when the
/// table knows it, exactly or as a pattern with `{1}` places; otherwise unchanged.
public func coreText(_ text: String) -> String {
    guard Localization.shared.isKorean else { return text }
    if let known = KoreanText.table[text] ?? KoreanText.core[text] { return known }
    for pattern in KoreanText.corePatterns {
        if let match = pattern.regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)) {
            let arguments = (1..<match.numberOfRanges).map { i in
                Range(match.range(at: i), in: text).map { String(text[$0]) } ?? ""
            }
            return LocalizedMessage.fill(pattern.korean, arguments.map { KoreanText.core[$0] ?? $0 })
        }
    }
    return text
}

/// A state word from the wire (`waiting_approval`), readable and in the app's language.
public func stateText(_ raw: String) -> String {
    let words = raw.replacingOccurrences(of: "_", with: " ")
    return Localization.shared.isKorean ? KoreanText.states[words] ?? words : words
}

/// The help text of a setting. The core describes settings in English.
public func settingText(_ key: String, _ english: String) -> String {
    Localization.shared.isKorean ? KoreanText.settings[key] ?? english : english
}

/// What an agent tool does. The core describes tools in English, for the model.
public func toolText(_ name: String, _ english: String) -> String {
    Localization.shared.isKorean ? KoreanText.tools[name] ?? english : english
}

extension KoreanText {
    struct Pattern: @unchecked Sendable {
        let regex: NSRegularExpression
        let korean: String
    }

    static let corePatterns: [Pattern] = core.filter { $0.key.contains("{1}") }
        .sorted { $0.key.count > $1.key.count }
        .compactMap { english, korean in
            var pattern = NSRegularExpression.escapedPattern(for: english)
            for n in 1...4 { pattern = pattern.replacingOccurrences(of: "\\{\(n)\\}", with: "(.+?)") }
            guard let regex = try? NSRegularExpression(pattern: "^\(pattern)$", options: .dotMatchesLineSeparators) else { return nil }
            return Pattern(regex: regex, korean: korean)
        }
}

extension Date {
    /// Like `formatted(date:time:)`, in the app's language.
    public func shown(date: Date.FormatStyle.DateStyle = .numeric, time: Date.FormatStyle.TimeStyle = .shortened) -> String {
        formatted(Date.FormatStyle(date: date, time: time, locale: Localization.shared.locale))
    }
}
