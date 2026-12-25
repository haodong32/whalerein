// Primary and secondary actions for the Cloud welcome sheet.

import SwiftUI

struct CloudWelcomeActions: View {
    let cloud: CloudSignInModel
    var onPairSelfHosted: () -> Void = {}

    var body: some View {
        VStack(spacing: 12) {
            Button {
                Task { await cloud.signIn() }
            } label: {
                HStack(spacing: 8) {
                    if cloud.phase == .starting {
                        ProgressView()
                            .controlSize(.small)
                    }
                    Text(L10n.cloudSignIn.key)
                        .font(.headline)
                }
                .frame(maxWidth: .infinity)
            }
            .glassButtonStyle(prominent: true, controlSize: .large)
            .disabled(cloud.isBusy)
            .accessibilityIdentifier("cloud.signIn")

            Button {
                onPairSelfHosted()
            } label: {
                Text(L10n.onboardingConnectSelfHosted.key)
                    .font(.body.weight(.medium))
                    .frame(maxWidth: .infinity)
            }
            .glassButtonStyle(controlSize: .large)
            .disabled(cloud.isBusy)
            .accessibilityIdentifier("cloud.selfHosted")
        }
        .frame(maxWidth: .infinity)
    }
}

/// Blocking sign-in progress. Signing out returns to this screen, and a completed
/// provider sheet lands here until the exchanged account is ready, so the
/// welcome page never doubles as a half-signed-in state.
struct CloudSignInProgressView: View {
    let phase: CloudSignInPhase
    var onCancel: (() -> Void)? = nil

    var body: some View {
        VStack(spacing: 12) {
            // VoiceOver reads the spinner and status as one `cloud.signingIn`
            // element; the optional Cancel button stays its own focus stop.
            VStack(spacing: 12) {
                ProgressView()
                Text(phase == .completing ? L10n.cloudCompleting.key : L10n.cloudSigningIn.key)
                    .foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("cloud.signingIn")

            if let onCancel {
                Button(L10n.commonCancel.key, action: onCancel)
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("cloud.signIn.cancel")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
