// Question freshness status banner backed by Core's AppQuestionsView snapshot.

import SwiftUI
import WhaleReinMobile

struct QuestionStatusView: View {
    let bridge: AppStateBridge

    private var questions: AppQuestionsView? { bridge.conversation?.questions }

    @ViewBuilder
    var body: some View {
        if let questions {
            switch questions.freshness {
            case .current, .unsupported:
                EmptyView()
            case .loading:
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L10n.commonLoading.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("questions.loading")
            case .stale, .unavailable:
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle")
                        .foregroundStyle(.orange)
                    Text(L10nKey.questionsUnavailable.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("questions.unavailable")
            }
        }
    }
}
