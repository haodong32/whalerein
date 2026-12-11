// Primary and secondary actions for the Cloud welcome sheet.

import SwiftUI

struct CloudWelcomeActions: View {
    let cloud: CloudSignInModel
    var onPairSelfHosted: () -> Void = {}

    var body: some View {
        VStack(spacing: 14) {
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
                        .font(.headline)
                }
                .foregroundStyle(Color(.systemBackground))
                .frame(maxWidth: .infinity)
                .padding(.vertical, 15)
                .background(Color.primary, in: Capsule())
            }
            .buttonStyle(.plain)
            .disabled(cloud.isBusy)
            .opacity(cloud.isBusy ? 0.65 : 1)
            .accessibilityIdentifier("cloud.signIn")

            Button {
                onPairSelfHosted()
            } label: {
                Text(L10n.onboardingConnectSelfHosted.key)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .disabled(cloud.isBusy)
            .accessibilityIdentifier("cloud.selfHosted")
        }
        .frame(maxWidth: .infinity)
    }}
