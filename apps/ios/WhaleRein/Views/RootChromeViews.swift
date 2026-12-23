// Root-level blocking surfaces: the revoked device screen and the placeholder
// shown while a conversation root is resolving.

import SwiftUI

/// Blocking state after a remote revocation. Pairing and forgetting both leave
/// this screen and clear navigation; neither requires finding Settings first.
struct RevokedDeviceView: View {
    let app: AppRuntime
    @State private var isForgetting = false

    var body: some View {
        NavigationStack {
            VStack(spacing: 16) {
                Spacer(minLength: 0)
                Image(systemName: "person.crop.circle.badge.xmark")
                    .font(.system(size: 44))
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                Text(L10n.revokedTitle.key)
                    .font(.title2.weight(.semibold))
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("revoked.title")
                Text(L10n.revokedBody.key)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)

                VStack(spacing: 12) {
                    if app.activeInstance?.isStandalone == true {
                        Button(L10n.revokedPair.key) {
                            app.beginRepairAfterRevocation()
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.large)
                        .accessibilityIdentifier("revoked.pair")
                    }

                    Button(L10n.revokedForget.key, role: .destructive) {
                        isForgetting = true
                        Task {
                            await app.forgetAfterRevocation()
                            isForgetting = false
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.large)
                    .disabled(isForgetting)
                    .accessibilityIdentifier("revoked.forget")
                }
                .padding(.top, 8)
                if let error = app.revocationForgetError {
                    Text(L10nKey.errorKey(for: error).key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .multilineTextAlignment(.center)
                        .accessibilityIdentifier("revoked.forgetError")
                }
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .padding(24)
            .navigationTitle(L10n.appName.key)
            .inlineNavigationTitle()
        }
    }
}

/// Locked-Keychain guidance shared by the paired placeholder and the cold-launch
/// root. When no bridge exists yet, retry must reload configuration/bridge;
/// when the bridge already exists, re-running bootstrap is sufficient.
struct KeychainLockedView: View {
    let app: AppRuntime

    var body: some View {
        VStack(spacing: 16) {
            Spacer(minLength: 0)
            Image(systemName: "lock.circle")
                .font(.system(size: 44))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(L10n.keychainLockedTitle.key)
                .font(.title3.weight(.semibold))
                .multilineTextAlignment(.center)
                .accessibilityIdentifier("keychain.locked.title")
            Text(L10n.keychainLockedBody.key)
                .font(.body)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            Text(L10n.errorKeychainUnavailable.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .accessibilityIdentifier("keychain.locked.error")
            Button(L10n.commonRetry.key) {
                Task {
                    if app.bridge == nil {
                        _ = await app.retryConfiguration()
                    } else {
                        await app.retryLaunch()
                    }
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("keychain.retry")
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("keychain.locked")
    }
}

struct ConversationRootPlaceholderView: View {
    let app: AppRuntime

    var body: some View {
        Group {
            switch app.rootState {
            case .restoring:
                ProgressView(L10n.conversationRestoring.key)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("conversation.restoring")
            case .empty(.noHosts):
                ContentUnavailableView {
                    Label(L10n.conversationNoHostsTitle.key, systemImage: "desktopcomputer")
                } description: {
                    Text(
                        app.activeInstance?.isStandalone == true
                            ? L10n.hostsEmpty.key
                            : L10n.hostsEmptyCloud.key
                    )
                } actions: {
                    if app.activeInstance?.isStandalone == true {
                        Button(L10n.hostsAdd.key) {
                            app.openManualPairing()
                        }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("conversation.addHost")

                        Button(L10n.commonRetry.key) {
                            Task { await app.bootstrapConversation() }
                        }
                        .buttonStyle(.bordered)
                        .accessibilityIdentifier("conversation.retry")
                    } else {
                        Button(L10n.commonRetry.key) {
                            Task { await app.bootstrapConversation() }
                        }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("conversation.retry")
                    }
                }
            case .empty(.noSessions):
                ContentUnavailableView {
                    Label(L10n.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
                } description: {
                    Text(L10n.sessionsEmpty.key)
                } actions: {
                    Button(L10n.commonRetry.key) {
                        Task { await app.bootstrapConversation() }
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("conversation.retry")
                }
            case .failed(.keychainUnavailable):
                KeychainLockedView(app: app)
            case .revoked:
                RevokedDeviceView(app: app)
            case .failed(let code):
                ContentUnavailableView {
                    Label(
                        code == .quotaExhausted
                            ? L10n.conversationQuotaTitle.key
                            : L10n.commonError.key,
                        systemImage: code == .quotaExhausted
                            ? "hourglass"
                            : "exclamationmark.triangle"
                    )
                } description: {
                    Text(L10nKey.errorKey(for: code).key)
                } actions: {
                    Button(L10n.commonRetry.key) {
                        Task { await app.retryLaunch() }
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("conversation.retry")
                }
            case .upgradeRequired(let code):
                ContentUnavailableView {
                    Label(L10n.conversationIncompatibleTitle.key, systemImage: "arrow.up.circle")
                } description: {
                    VStack(spacing: 8) {
                        Text(L10nKey.errorKey(for: code).key)
                            .accessibilityIdentifier("conversation.upgradeRequired")
                        Text(L10n.conversationUpgradeGuidance.key)
                            .font(.footnote)
                            .accessibilityIdentifier("conversation.upgradeGuidance")
                    }
                } actions: {
                    Button(L10n.commonRetry.key) {
                        Task {
                            // `bootstrapConversation` is gated on a fresh
                            // bootstrap and on no open conversation; a
                            // mid-session incompatibility has both, so the
                            // recovery entry has to reset that gate and
                            // re-attempt the authoritative Host/session load.
                            await app.retryBlockedRoot()
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("conversation.upgradeRetry")
                }
            case .ready:
                if app.bridge?.shell?.loading == true {
                    // The cached projection is on screen and the authoritative
                    // shell is still landing: a lightweight indicator replaces
                    // the blocking workbench placeholder instead of a full-screen
                    // restore.
                    VStack(spacing: 12) {
                        ProgressView()
                        Text(L10n.conversationConnectionConnecting.key)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("conversation.connecting")
                } else {
                    ContentUnavailableView {
                        Label(L10n.switcherTitle.key, systemImage: "bubble.left.and.bubble.right")
                    }
                    .accessibilityIdentifier("conversation.placeholder")
                }
            }
        }
        .navigationTitle(L10nKey.appName.key)
        .inlineNavigationTitle()
    }
}

extension AppScenePhase {
    init(_ phase: ScenePhase) {
        switch phase {
        case .active:
            self = .active
        case .inactive:
            self = .inactive
        case .background:
            self = .background
        @unknown default:
            self = .active
        }
    }
}

#Preview {
    Text(verbatim: "WhaleRein")
}
