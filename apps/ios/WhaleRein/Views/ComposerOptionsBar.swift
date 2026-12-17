// Compact model badge above the composer that opens the shared options sheet.

import SwiftUI
import WhaleReinMobile

struct ComposerOptionsBar: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let open: () -> Void

    private var effective: EffectiveModelView? {
        guard let mgmt = bridge.sessionManagement,
              mgmt.session?.hostId == hostId,
              mgmt.session?.sessionId == sessionId
        else { return nil }
        return mgmt.effectiveModel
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
                HStack(spacing: 5) {
                    if effective?.disambiguateProvider == true,
                       let provider = effective?.providerName, !provider.isEmpty {
                        Text(verbatim: provider)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text(verbatim: "/")
                            .foregroundStyle(.tertiary)
                    }
                    Text(verbatim: effective?.modelName ?? L10nKey.modelTitle.string)
                        .lineLimit(1)
                    if let effort = effective?.effortName ?? effective?.effort, !effort.isEmpty {
                        Text(verbatim: "·")
                            .foregroundStyle(.tertiary)
                        Text(verbatim: effort)
                            .foregroundStyle(.secondary)
                    }
                    Image(systemName: "chevron.up.chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                }
                .font(.caption.weight(.medium))
                .foregroundStyle(.primary)
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .liquidGlass(in: Capsule())
            }
            .buttonStyle(.plain)
            .disabled(!canSelect)
            .opacity(canSelect ? 1 : 0.55)
            .accessibilityIdentifier("composer.model")
            Spacer(minLength: 0)
        }
        .padding(.vertical, 2)
    }
}
