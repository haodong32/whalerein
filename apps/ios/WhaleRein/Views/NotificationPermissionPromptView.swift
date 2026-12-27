// First-run notification permission prompt.
//
// Value-driven: the caller supplies the two outcomes, so the same view renders
// in the settings page and in snapshot fixtures without a model.

import SwiftUI

struct NotificationPermissionPromptView: View {
    var onAllow: () -> Void = {}
    var onNotNow: () -> Void = {}

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @State private var measuredContentHeight: CGFloat = 0
    @State private var largeSheetViewportHeight: CGFloat = 0

    /// Fallback detent height before the first geometry pass measures
    /// `promptBody`, sized near the typical compact prompt height so the sheet
    /// does not jump on presentation.
    static let fallbackCompactDetentHeight: CGFloat = 320

    var body: some View {
        presentedContent
            .presentationDragIndicator(.visible)
    }

    @ViewBuilder
    private var presentedContent: some View {
        if Self.usesLargeSheet(for: dynamicTypeSize) {
            content
                .presentationDetents([.large])
                .presentationSizing(.page)
        } else {
            content
                .presentationDetents([
                    .height(Self.compactDetentHeight(for: measuredContentHeight))
                ])
                .presentationSizing(.fitted)
        }
    }

    /// Accessibility text sizes would compress and truncate the title, body and
    /// primary action label inside a compact sheet, so those sizes use a large,
    /// scrollable sheet instead.
    static func usesLargeSheet(for dynamicTypeSize: DynamicTypeSize) -> Bool {
        dynamicTypeSize.isAccessibilitySize
    }

    /// Resolves the compact sheet detent height from the measured content
    /// height, falling back to `fallbackCompactDetentHeight` before the first
    /// geometry pass or if measurement produces a non-positive/non-finite value.
    static func compactDetentHeight(for measuredHeight: CGFloat) -> CGFloat {
        guard measuredHeight.isFinite, measuredHeight > 0 else {
            return fallbackCompactDetentHeight
        }
        return ceil(measuredHeight)
    }

    /// Bottom padding inside the safe area: compact iPhone sheets already sit
    /// above the home-indicator safe area, while regular-width iPad sheets and
    /// scrollable accessibility sheets need full breathing room at the bottom.
    static func bottomPadding(
        for dynamicTypeSize: DynamicTypeSize,
        horizontalSizeClass: UserInterfaceSizeClass?
    ) -> CGFloat {
        if usesLargeSheet(for: dynamicTypeSize) {
            return 16
        }
        if horizontalSizeClass == .regular {
            return 24
        }
        return 8
    }

    @ViewBuilder
    private var content: some View {
        if Self.usesLargeSheet(for: dynamicTypeSize) {
            ScrollView {
                promptBody(pinActionsToBottom: true)
                    .frame(
                        minHeight: largeSheetViewportHeight > 0 ? largeSheetViewportHeight : nil
                    )
            }
            .onGeometryChange(for: CGFloat.self) { proxy in
                proxy.size.height
            } action: { height in
                if height.isFinite, height > 0 {
                    largeSheetViewportHeight = height
                }
            }
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("notifications.permission.prompt")
        } else {
            ViewThatFits(in: .vertical) {
                measuredPromptBody
                ScrollView {
                    measuredPromptBody
                }
            }
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("notifications.permission.prompt")
        }
    }

    private var measuredPromptBody: some View {
        promptBody(pinActionsToBottom: false)
            .fixedSize(horizontal: false, vertical: true)
            .onGeometryChange(for: CGFloat.self) { proxy in
                proxy.size.height
            } action: { height in
                if height > 0 {
                    measuredContentHeight = height
                }
            }
    }

    private func promptBody(pinActionsToBottom: Bool) -> some View {
        VStack(spacing: pinActionsToBottom ? 0 : 24) {
            VStack(spacing: 20) {
                Image(systemName: "bell.badge.fill")
                    .font(.system(size: 44, weight: .semibold))
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                VStack(spacing: 8) {
                    Text(L10n.notificationsPermissionTitle.key)
                        .font(.title2.weight(.semibold))
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                    Text(L10n.notificationsPermissionMessage.key)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            if pinActionsToBottom {
                Spacer(minLength: 24)
            }

            VStack(spacing: 12) {
                Button {
                    onAllow()
                } label: {
                    Text(L10n.notificationsPermissionAllow.key)
                        .fontWeight(.semibold)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .buttonBorderShape(.capsule)
                .controlSize(.large)
                .accessibilityIdentifier("notifications.permission.allow")
                Button {
                    onNotNow()
                } label: {
                    Text(L10n.notificationsPermissionNotNow.key)
                        .fontWeight(.medium)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .buttonBorderShape(.capsule)
                .tint(.primary)
                .controlSize(.large)
                .accessibilityIdentifier("notifications.permission.notNow")
            }
        }
        .padding(.horizontal, 24)
        .padding(.top, 28)
        .padding(
            .bottom,
            Self.bottomPadding(
                for: dynamicTypeSize,
                horizontalSizeClass: horizontalSizeClass
            )
        )
        .frame(maxWidth: 440)
        .frame(maxWidth: .infinity)
    }
}
