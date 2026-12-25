// First-run notification permission prompt.
//
// Value-driven: the caller supplies the two outcomes, so the same view renders
// in the settings page and in snapshot fixtures without a model.

import SwiftUI

struct NotificationPermissionPromptView: View {
    var onAllow: () -> Void = {}
    var onNotNow: () -> Void = {}

    var body: some View {
        VStack(spacing: 20) {
            Image(systemName: "bell.badge.fill")
                .font(.system(size: 44, weight: .semibold))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(spacing: 8) {
                Text(L10n.notificationsPermissionTitle.key)
                    .font(.title2.weight(.semibold))
                    .multilineTextAlignment(.center)
                Text(L10n.notificationsPermissionMessage.key)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }
            VStack(spacing: 10) {
                Button {
                    onAllow()
                } label: {
                    Text(L10n.notificationsPermissionAllow.key)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .accessibilityIdentifier("notifications.permission.allow")
                Button {
                    onNotNow()
                } label: {
                    Text(L10n.notificationsPermissionNotNow.key)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.large)
                .accessibilityIdentifier("notifications.permission.notNow")
            }
        }
        .padding(24)
        .presentationDetents([.medium])
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("notifications.permission.prompt")
    }
}
