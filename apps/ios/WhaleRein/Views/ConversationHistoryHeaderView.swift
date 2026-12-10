// Older-history pagination header backed directly by Core's HistoryView snapshot.

import SwiftUI
import WhaleReinMobile

struct ConversationHistoryHeaderView: View {
    let bridge: AppStateBridge

    private var history: HistoryView? { bridge.conversation?.history }

    @ViewBuilder
    var body: some View {
        if let history {
            if history.loading {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L10n.conversationLoadingEarlier.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
                .accessibilityIdentifier("conversation.history.loading")
            } else if let error = history.error {
                VStack(spacing: 6) {
                    Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Button(L10n.commonRetry.key) {
                        Task { await bridge.loadOlderHistory() }
                    }
                    .font(.caption)
                    .accessibilityIdentifier("conversation.history.retry")
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
            } else if history.hasMore {
                Button(L10n.conversationLoadingEarlier.key) {
                    Task { await bridge.loadOlderHistory() }
                }
                .font(.caption)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
                .accessibilityIdentifier("conversation.history.loadOlder")
            }
        }
    }
}
