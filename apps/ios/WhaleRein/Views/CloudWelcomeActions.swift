// Primary and secondary actions for the Cloud welcome sheet.

import SwiftUI

struct CloudWelcomeActions: View {
    let cloud: CloudSignInModel
    var onPairSelfHosted: () -> Void = {}

    var body: some View {
        VStack(spacing: 12) {
            primaryButton
            secondaryButton
        }
        .frame(maxWidth: .infinity)
    }

    @ViewBuilder
    private var primaryButton: some View {
        let button = Button {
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
        .controlSize(.large)
        .disabled(cloud.isBusy)
        .accessibilityIdentifier("cloud.signIn")

        if #available(iOS 26.0, *) {
            button.buttonStyle(.glassProminent)
        } else {
            button.buttonStyle(.borderedProminent)
        }
    }

    @ViewBuilder
    private var secondaryButton: some View {
        let button = Button {
            onPairSelfHosted()
        } label: {
            Text(L10n.onboardingConnectSelfHosted.key)
                .font(.body.weight(.medium))
                .frame(maxWidth: .infinity)
        }
        .controlSize(.large)
        .disabled(cloud.isBusy)
        .accessibilityIdentifier("cloud.selfHosted")

        if #available(iOS 26.0, *) {
            button.buttonStyle(.glass)
        } else {
            button.buttonStyle(.bordered)
        }
    }
}

/// Blocking sign-in progress. Signing out returns to this screen, and a completed
/// provider sheet lands here until the exchanged account is ready, so the
/// welcome page never doubles as a half-signed-in state.
struct CloudSignInProgressView: View {
    let phase: CloudSignInPhase

    var body: some View {
        VStack(spacing: 12) {
            ProgressView()
            Text(phase == .completing ? L10n.cloudCompleting.key : L10n.cloudSigningIn.key)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("cloud.signingIn")
    }
}
