// Primary and secondary actions for the Cloud welcome sheet.

import SwiftUI

struct CloudWelcomeActions: View {
    let cloud: CloudSignInModel
    var onPairSelfHosted: () -> Void = {}

    var body: some View {
        VStack(spacing: 10) {
            Button {
                Task { await cloud.signIn() }
            } label: {
                HStack(spacing: 8) {
                    if cloud.phase == .starting {
                        ProgressView()
                            .controlSize(.small)
                            .tint(Color(.systemBackground))
                    }
                    Text(L10n.cloudSignIn.key)
                        .font(.body.weight(.semibold))
                }
                .foregroundStyle(Color(.systemBackground))
                .frame(maxWidth: .infinity, minHeight: 50)
                .background(Color.primary, in: Capsule())
            }
            .buttonStyle(MonochromeCapsuleButtonStyle())
            .disabled(cloud.isBusy)
            .opacity(cloud.isBusy ? 0.65 : 1)
            .accessibilityIdentifier("cloud.signIn")

            Button {
                onPairSelfHosted()
            } label: {
                Text(L10n.onboardingConnectSelfHosted.key)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, minHeight: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(cloud.isBusy)
            .accessibilityIdentifier("cloud.selfHosted")
        }
        .frame(maxWidth: .infinity)
    }
}

private struct MonochromeCapsuleButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(configuration.isPressed ? 0.985 : 1)
            .opacity(configuration.isPressed ? 0.85 : 1)
            .animation(.easeOut(duration: 0.14), value: configuration.isPressed)
    }
}
