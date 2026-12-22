import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// The tools a chat reply used, step by step, with any approval it waits for right here in the
/// chat. Tool results are untrusted page/app text: they are summarised, never shown as instructions.
struct ToolActivityView: View {
    @Bindable var state: AppState
    let line: ChatLine
    @State private var expanded = true

    private var steps: [AgentStepEventPayload] {
        state.toolSteps(for: line).filter { $0.phase == .execute && $0.detail.tool != nil && $0.detail.tool != "final_answer" }
    }

    private var controlsApps: Bool {
        steps.contains { ($0.detail.tool ?? "").hasPrefix("ui_") }
    }

    var body: some View {
        let approvals = state.toolApprovals(for: line)
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Button {
                    withAnimation(.easeOut(duration: 0.15)) { expanded.toggle() }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: expanded ? "chevron.down" : "chevron.right").font(.caption2.weight(.semibold))
                        Image(systemName: controlsApps ? "cursorarrow.click.2" : "wrench.and.screwdriver")
                        Text(summary).font(.caption.weight(.medium))
                    }
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L("Tools used: \(summary)"))
                Spacer(minLength: 4)
                if line.streaming {
                    // Always visible while tools may act: stops the reply and every tool it runs.
                    Button(role: .destructive) {
                        state.cancelGeneration()
                    } label: {
                        Label(controlsApps ? L("Stop controlling") : L("Stop"), systemImage: "stop.fill")
                            .font(.caption.weight(.semibold))
                    }
                    .controlSize(.small)
                    .help(L("Stop the reply and every tool it is running"))
                    .accessibilityIdentifier("chat.tools.stop")
                }
            }
            if expanded {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(steps, id: \.seq) { step in
                        ToolStepRow(step: step)
                    }
                    if steps.isEmpty, line.streaming {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.mini)
                            Text(L("Choosing tools…")).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                .padding(.leading, 14)
            }
            ForEach(approvals) { approval in
                ApprovalRow(approval: approval) { approval, allow, scope, confirm in
                    Task { await state.decide(approval, allow: allow, scope: scope, confirm: confirm) }
                }
                .padding(10)
                .background(RoundedRectangle(cornerRadius: 10).strokeBorder(Color.caution.opacity(0.7)))
            }
        }
        .padding(.horizontal, 4)
    }

    private var summary: String {
        let count = steps.count
        if count == 0 { return line.streaming ? L("Using tools") : L("No tools were needed") }
        let names = Array(Set(steps.compactMap { ToolStepRow.shortName($0.detail.tool ?? "") })).sorted()
        return (count == 1 ? L("1 tool step") : L("\(count) tool steps")) + " · " + names.joined(separator: ", ")
    }
}

struct ToolStepRow: View {
    let step: AgentStepEventPayload

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            statusIcon.frame(width: 14)
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.caption).lineLimit(2)
                if let error = step.detail.error, step.status != .completed {
                    Text(coreText(error)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                }
            }
        }
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder private var statusIcon: some View {
        switch step.status {
        case .started: ProgressView().controlSize(.mini)
        case .completed: Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).font(.caption)
        case .failed: Image(systemName: "xmark.circle.fill").foregroundStyle(.red).font(.caption)
        case .unknownOutcome: Image(systemName: "questionmark.circle.fill").foregroundStyle(Color.caution).font(.caption)
        }
    }

    private func arg(_ key: String) -> String? {
        switch step.detail.arguments?[key] {
        case .string(let s): s
        case .number(let n): String(Int(n))
        default: nil
        }
    }

    var title: String {
        let tool = step.detail.tool ?? ""
        switch tool {
        case "web_search": return L("Searched the web for “\(arg("query") ?? "")”")
        case "web_read":
            let url = arg("url").flatMap { URL(string: $0)?.host() } ?? arg("url") ?? ""
            return L("Read a page on \(url)")
        case "current_time": return L("Checked the time")
        case "account_sign_in_help": return L("Looked up how to sign in")
        case "calculator": return L("Calculated \(arg("expression") ?? "")")
        case "memory_search": return L("Searched long-term memory for “\(arg("query") ?? "")”")
        case "list_apps": return L("Listed apps")
        case "open_app": return L("Opened \(arg("app") ?? arg("bundle_id") ?? L("an app"))")
        case "create_note": return L("Created a note")
        case "ui_snapshot": return L("Read the window of \(arg("app") ?? L("an app"))")
        case "ui_click": return L("Clicked in \(arg("app") ?? L("an app"))")
        case "ui_type": return L("Typed into \(arg("app") ?? L("an app"))")
        case "ui_key": return L("Pressed \(arg("key") ?? L("a key")) in \(arg("app") ?? L("an app"))")
        case "ui_scroll": return L("Scrolled in \(arg("app") ?? L("an app"))")
        default: return tool.replacingOccurrences(of: "_", with: " ")
        }
    }

    static func shortName(_ tool: String) -> String? {
        switch tool {
        case "web_search", "web_read": L("web")
        case "memory_search": L("memory")
        case "current_time": L("time")
        case "calculator": L("calculator")
        case "account_sign_in_help": L("account")
        case "list_apps", "open_app", "create_note": L("apps")
        case let t where t.hasPrefix("ui_"): L("computer control")
        default: tool.isEmpty ? nil : tool
        }
    }
}
