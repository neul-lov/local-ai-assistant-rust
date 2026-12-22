import AppKit
import LAIAssistantKit
import SwiftUI

extension Color {
    /// Amber for "needs attention" states. Plain `.yellow` is unreadable on a light background, so
    /// light mode uses a darker amber and dark mode the system yellow.
    static let caution = Color(nsColor: .caution)
}

extension NSColor {
    static let caution = NSColor(name: NSColor.Name("LAICaution")) { appearance in
        appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
            ? .systemYellow
            : NSColor(srgbRed: 0.70, green: 0.47, blue: 0.0, alpha: 1)
    }
}

/// Settings → Appearance: System / Light / Dark, applied to every window as soon as it is picked.
/// Available while the core is unreachable (the choice is saved to the core when it reconnects).
struct AppearanceTab: View {
    @Bindable var state: AppState

    var body: some View {
        Form {
            Section {
                HStack(spacing: 14) {
                    ForEach(AppearanceSetting.allCases, id: \.self) { choice in
                        AppearanceChoiceButton(choice: choice, selected: state.appearance == choice) {
                            Task { await state.setAppearance(choice) }
                        }
                    }
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 6)
                Text(explanation).font(.caption).foregroundStyle(.secondary)
            } header: {
                Text(L("Appearance"))
            } footer: {
                Text(L("Also in the menu bar popover, next to Quit.")).font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Picker(L("App language"), selection: Binding(
                    get: { Localization.shared.setting },
                    set: { Localization.shared.setting = $0 }
                )) {
                    ForEach(LanguageSetting.allCases, id: \.self) { Text($0.label).tag($0) }
                }
                .accessibilityIdentifier("appearance.language")
                Text(L("Changes the app at once. The assistant answers in the language you write in."))
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Text(L("Language"))
            }
        }
        .formStyle(.grouped)
    }

    private var explanation: String {
        switch state.appearance {
        case .system: L("Follows macOS, including its automatic switch between light and dark during the day.")
        case .light: L("Always light, whatever macOS uses.")
        case .dark: L("Always dark, whatever macOS uses.")
        }
    }
}

/// One choice: a small preview of a window in that appearance, its name and a selection ring.
struct AppearanceChoiceButton: View {
    let choice: AppearanceSetting
    let selected: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            VStack(spacing: 6) {
                preview
                    .frame(width: 104, height: 66)
                    .clipShape(RoundedRectangle(cornerRadius: 8))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8)
                            .strokeBorder(selected ? Color.accentColor : Color.secondary.opacity(0.35), lineWidth: selected ? 3 : 1)
                    )
                Label(choice.label, systemImage: choice.symbol)
                    .font(.callout.weight(selected ? .semibold : .regular))
                    .foregroundStyle(selected ? Color.accentColor : Color.primary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(choice.label)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    @ViewBuilder private var preview: some View {
        switch choice {
        case .light: WindowSketch(appearance: .aqua)
        case .dark: WindowSketch(appearance: .darkAqua)
        case .system:
            HStack(spacing: 0) {
                WindowSketch(appearance: .aqua)
                WindowSketch(appearance: .darkAqua)
            }
        }
    }
}

/// A sketch of a chat window drawn in a fixed appearance, whatever the app's current one.
private struct WindowSketch: View {
    let appearance: NSAppearance.Name

    var body: some View {
        let dark = appearance == .darkAqua
        ZStack(alignment: .topLeading) {
            (dark ? Color(white: 0.17) : Color(white: 0.96))
            VStack(alignment: .leading, spacing: 5) {
                RoundedRectangle(cornerRadius: 3).fill(dark ? Color(white: 0.32) : Color(white: 0.82)).frame(width: 46, height: 8)
                RoundedRectangle(cornerRadius: 3).fill(Color.accentColor.opacity(0.6)).frame(width: 34, height: 8)
                    .frame(maxWidth: .infinity, alignment: .trailing)
                RoundedRectangle(cornerRadius: 3).fill(dark ? Color(white: 0.32) : Color(white: 0.82)).frame(width: 52, height: 8)
            }
            .padding(8)
        }
    }
}
