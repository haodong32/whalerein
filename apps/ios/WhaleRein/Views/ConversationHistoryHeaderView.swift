// Older-history pagination header backed directly by Core's HistoryView snapshot.

import SwiftUI
import WhaleReinMobile

struct ConversationHistoryHeaderView: View {
    let bridge: AppStateBridge

    private var history: HistoryView? { bridge.conversation?.history }

    @ViewBuilder
    var body: some View {
        if let history, !(bridge.conversation?.timeline.isEmpty ?? true) {
            if history.loading {
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 8)
                    .accessibilityLabel(L10n.conversationLoadingEarlier.key)
                    .accessibilityIdentifier("conversation.history.loading")
            } else if let error = history.error {
                VStack(spacing: 6) {
                    Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Button(L10n.commonRetry.key) {
                        Task { await bridge.loadOlderHistory() }
                    }
                    .font(.caption.weight(.medium))
                    .buttonStyle(.borderless)
                    .accessibilityIdentifier("conversation.history.retry")
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
            } else if history.canLoadOlder {
                Button {
                    Task { await bridge.loadOlderHistory() }
                } label: {
                    Text(L10n.conversationLoadEarlier.key)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(Color(.tertiarySystemFill), in: Capsule())
                }
                .buttonStyle(.plain)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 6)
                .accessibilityIdentifier("conversation.history.loadOlder")
            } else if history.windowCapped {
                Text(L10n.conversationWindowCapped.key)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 8)
                    .accessibilityIdentifier("conversation.history.windowCapped")
            }
        }
    }
}
