// Scroll-edge treatment and floating-composer backdrop for ConversationView.

import SwiftUI

// MARK: - Scroll edge

/// iOS 26 gets the native soft scroll-edge treatment; earlier releases get a
/// subtle bottom feather so the transcript never collides with the composer.
struct ConversationScrollEdgeModifier: ViewModifier {
    func body(content: Content) -> some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            content.scrollEdgeEffectStyle(.soft, for: .all)
        } else {
            content.overlay(alignment: .bottom) { feather }
        }
        #else
        content.overlay(alignment: .bottom) { feather }
        #endif
    }

    private var feather: some View {
        LinearGradient(
            colors: [Color(.systemBackground).opacity(0), Color(.systemBackground)],
            startPoint: .top,
            endPoint: .bottom
        )
        .frame(height: 28)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Softens transcript content passing behind the floating composer (including
/// the upper model chip row, which extends above UIKit's default bottom edge
/// effect band) across all iOS versions.
struct ComposerBackdropModifier: ViewModifier {
    func body(content: Content) -> some View {
        content.background { feather }
    }

    private var feather: some View {
        LinearGradient(
            stops: [
                .init(color: Color(.systemBackground).opacity(0), location: 0),
                .init(color: Color(.systemBackground).opacity(0.72), location: 0.28),
                .init(color: Color(.systemBackground).opacity(0.92), location: 0.62),
                .init(color: Color(.systemBackground), location: 1),
            ],
            startPoint: .top,
            endPoint: .bottom
        )
        .ignoresSafeArea(edges: .bottom)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

// MARK: - Composer status banner

/// Single deduplicated banner above the composer: shows either a distinct
/// action error or the confirmed-offline recovery strip, never both stacked.
struct ComposerStatusBanner: View {
    let actionError: L10nKey?
    let isConfirmedOffline: Bool
    let isUnavailable: Bool
    let offlineLabel: String
    let canReconnect: Bool
    let onDismissError: () -> Void
    let onReconnect: () -> Void

    var body: some View {
        let sameAsOffline = isConfirmedOffline && actionError?.string == offlineLabel
        if let errorKey = actionError, !sameAsOffline {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .accessibilityHidden(true)
                Text(errorKey.key)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Button(action: onDismissError) {
                    Image(systemName: "xmark")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 36, height: 36)
                        .contentShape(Rectangle())
                        .padding(-6)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L10n.commonClose.key)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .accessibilityIdentifier("composer.error")
        } else if isConfirmedOffline {
            HStack(spacing: 8) {
                Image(systemName: isUnavailable ? "exclamationmark.triangle.fill" : "wifi.slash")
                    .font(.caption)
                    .foregroundStyle(isUnavailable ? Color.orange : Color.secondary)
                    .accessibilityHidden(true)
                Text(verbatim: offlineLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                if canReconnect {
                    Button(L10n.conversationReconnect.key, action: onReconnect)
                        .font(.caption.weight(.semibold))
                        .buttonStyle(.borderless)
                        .accessibilityIdentifier("composer.reconnect")
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("composer.recovery")
        }
    }
}

// MARK: - Title menu

/// Navigation title menu items for ConversationView, keeping the screen file
/// within the view-size budget.
struct ConversationTitleMenuContent: View {
    let canFork: Bool
    let reasoningVisible: Bool
    let wrapCodeLines: Bool
    let onShowDetails: () -> Void
    let onFork: () -> Void
    let onToggleReasoning: (() -> Void)?
    let onToggleWrapCodeLines: (() -> Void)?

    var body: some View {
        Button(L10n.sessionsDetailsTitle.key, action: onShowDetails)
        if canFork {
            Button(L10n.sessionsForkAction.key, action: onFork)
        }
        if onToggleReasoning != nil || onToggleWrapCodeLines != nil {
            Divider()
        }
        if let onToggleReasoning {
            toggleButton(
                title: L10n.settingsReasoning.key,
                isOn: reasoningVisible,
                action: onToggleReasoning
            )
        }
        if let onToggleWrapCodeLines {
            toggleButton(
                title: L10n.settingsWrapCodeLines.key,
                isOn: wrapCodeLines,
                action: onToggleWrapCodeLines
            )
        }
    }

    @ViewBuilder
    private func toggleButton(
        title: LocalizedStringKey,
        isOn: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            if isOn {
                Label(title, systemImage: "checkmark")
            } else {
                Text(title)
            }
        }
    }
}

/// Floating jump-to-bottom button anchored above the composer safe-area inset.
struct ConversationJumpToBottomButton: View {
    let hasUnreadBelow: Bool
    let action: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Button(action: action) {
            Image(systemName: "arrow.down")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(.primary)
                .frame(width: 40, height: 40)
                .liquidGlass(in: Circle())
                .overlay(alignment: .topTrailing) {
                    if hasUnreadBelow {
                        Circle()
                            .fill(Color(.secondaryLabel))
                            .frame(width: 9, height: 9)
                            .offset(x: -1, y: 1)
                            .accessibilityHidden(true)
                    }
                }
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .transition(reduceMotion ? .opacity : .scale.combined(with: .opacity))
        .accessibilityLabel(Text(L10n.conversationScrollToBottom.key))
        .accessibilityIdentifier("conversation.jumpToBottom")
    }
}
