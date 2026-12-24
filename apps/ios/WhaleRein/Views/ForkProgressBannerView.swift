// Fork-in-progress capsule shown at the top of the root while a fork runs.

import SwiftUI

struct ForkProgressBannerView: View {
    var body: some View {
        HStack(spacing: 8) {
            ProgressView()
                .controlSize(.small)
            Text(L10nKey.conversationForkInProgress.key)
                .font(.footnote.weight(.medium))
                .foregroundStyle(.primary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(.regularMaterial, in: Capsule())
        .overlay(
            Capsule().strokeBorder(Color(.separator).opacity(0.4), lineWidth: 0.5)
        )
        .padding(.top, 8)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("conversation.fork.progress")
    }
}
