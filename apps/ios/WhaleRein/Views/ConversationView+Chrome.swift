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

/// Keeps the floating composer legible over content on pre-iOS 26 releases
/// where the native scroll-edge effect is unavailable.
struct ComposerBackdropModifier: ViewModifier {
    func body(content: Content) -> some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            content
        } else {
            content.background { feather }
        }
        #else
        content.background { feather }
        #endif
    }

    private var feather: some View {
        LinearGradient(
            colors: [Color(.systemBackground).opacity(0), Color(.systemBackground)],
            startPoint: .top,
            endPoint: .bottom
        )
        .ignoresSafeArea(edges: .bottom)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}
