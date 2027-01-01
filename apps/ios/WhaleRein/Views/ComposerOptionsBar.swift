// Compact model badge above the composer that opens the shared options sheet.

import SwiftUI
import WhaleReinMobile

struct ComposerOptionsBar: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let open: () -> Void

    private var management: SessionManagementSnapshot? {
        guard let mgmt = bridge.sessionManagement,
              mgmt.session?.hostId == hostId,
              mgmt.session?.sessionId == sessionId
        else { return nil }
        return mgmt
    }

    private var effective: EffectiveModelView? {
        management?.picker?.effective ?? management?.effectiveModel
    }

    private var badgeState: ModelBadgeState {
        management?.modelBadgeState ?? .loading
    }

    private var isSubmitting: Bool {
        management?.selection.status == .submitting
    }

    func isBusy(canSelect: Bool) -> Bool {
        if isSubmitting {
            return true
        }
        return effective == nil && canSelect && badgeState == .loading
    }

    func hasWarning(canSelect: Bool) -> Bool {
        guard let management else { return false }
        if management.selection.status == .failed || management.selection.status == .uncertain {
            return true
        }
        if management.picker?.stale == true {
            return true
        }
        return effective == nil && canSelect && badgeState == .failed
    }

    @ViewBuilder
    var body: some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            GlassEffectContainer(spacing: 6) {
                optionsScroll
            }
        } else {
            optionsScroll
        }
        #else
        optionsScroll
        #endif
    }

    private var optionsScroll: some View {
        let canSelect = bridge.conversation?.composer.canSelectModel == true
        return HStack {
            Button(action: open) {
                HStack(spacing: 6) {
                    leadingGlyph(canSelect: canSelect)
                    if effective?.disambiguateProvider == true,
                       let provider = effective?.providerName, !provider.isEmpty {
                        Text(verbatim: provider)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text(verbatim: "/")
                            .foregroundStyle(.tertiary)
                    }
                    Text(verbatim: titleText(canSelect: canSelect))
                        .foregroundStyle(titleColor(canSelect: canSelect))
                        .lineLimit(1)
                    if let effort = effective?.effortName ?? effective?.effort, !effort.isEmpty {
                        Text(verbatim: effort)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(canSelect ? Color.accentColor : Color.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                (canSelect ? Color.accentColor : Color.secondary).opacity(0.12),
                                in: Capsule()
                            )
                            .lineLimit(1)
                    }
                    if canSelect {
                        Image(systemName: "chevron.up.chevron.down")
                            .font(.system(size: 9, weight: .semibold))
                            .foregroundStyle(.tertiary)
                            .accessibilityHidden(true)
                    }
                }
                .font(.caption.weight(.medium))
                .foregroundStyle(.primary)
                .padding(.leading, 10)
                .padding(.trailing, canSelect ? 10 : 12)
                .padding(.vertical, 6)
                .liquidGlass(in: Capsule())
                .overlay {
                    Capsule()
                        .strokeBorder(Color(.separator).opacity(0.28), lineWidth: 0.5)
                }
            }
            .buttonStyle(CapsulePressButtonStyle())
            .disabled(!canSelect)
            .opacity(canSelect ? 1 : 0.65)
            .accessibilityIdentifier("composer.model")
            Spacer(minLength: 0)
        }
        .padding(.vertical, 2)
    }

    func titleText(canSelect: Bool) -> String {
        if let name = effective?.modelName, !name.isEmpty {
            return name
        }
        guard canSelect else {
            return L10nKey.modelOffline.string
        }
        switch badgeState {
        case .known, .unselected:
            return L10nKey.modelChoose.string
        case .loading:
            return L10nKey.modelLoading.string
        case .failed:
            return L10nKey.modelLoadFailed.string
        }
    }

    private func titleColor(canSelect: Bool) -> Color {
        if effective != nil {
            return .primary
        }
        return canSelect ? .secondary : Color(.tertiaryLabel)
    }

    @ViewBuilder
    private func leadingGlyph(canSelect: Bool) -> some View {
        if isBusy(canSelect: canSelect) {
            ProgressView()
                .controlSize(.mini)
                .frame(width: 12, height: 12)
                .accessibilityHidden(true)
        } else if hasWarning(canSelect: canSelect) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 11))
                .foregroundStyle(.orange)
                .accessibilityHidden(true)
        } else {
            Image(systemName: "sparkles")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(canSelect ? Color.accentColor : Color.secondary)
                .accessibilityHidden(true)
        }
    }
}

private struct CapsulePressButtonStyle: ButtonStyle {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .opacity(configuration.isPressed ? 0.72 : 1)
            .scaleEffect(!reduceMotion && configuration.isPressed ? 0.97 : 1)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: configuration.isPressed)
    }
}
