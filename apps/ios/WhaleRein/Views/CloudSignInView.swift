// Cloud welcome and computer directory.
//
// The primary action opens the official hosted sign-in page in the system
// sheet. The welcome secondary action switches to Standalone before opening
// invitation pairing; the directory never offers pairing and distinguishes
// empty, authorized, eligible, offline and unavailable computers. Sessions only
// open after Core confirms the grant.

import SwiftUI

struct CloudSignInRootView: View {
    let cloud: CloudSignInModel
    let serviceSelection: ServiceSelectionContext
    /// Authoritative Host status. Before the first snapshot exists the Cloud
    /// directory's own presence hint is the only available signal.
    let appState: AppStateBridge?
    /// Injected by the shell so this screen never reads the app environment.
    var onPairSelfHosted: () -> Void = {}
    var onOpenDeveloperTools: () -> Void = {}

    var body: some View {
        NavigationStack {
            if let account = cloud.account {
                if let hostName = cloud.autoConnectingHostName {
                    CloudAutoConnectingView(
                        hostName: hostName,
                        onShowAllHosts: { cloud.directory.showAllHosts() }
                    )
                    .navigationTitle("")
                    .inlineNavigationTitle()
                } else {
                    CloudDirectoryView(
                        cloud: cloud,
                        account: account,
                        appState: appState
                    )
                    .navigationTitle(L10n.cloudDirectoryTitle.key)
                    .largeNavigationTitle()
                }
            } else {
                CloudWelcomeView(
                    cloud: cloud,
                    serviceSelection: serviceSelection,
                    onPairSelfHosted: onPairSelfHosted,
                    onOpenDeveloperTools: onOpenDeveloperTools
                )
            }
        }
    }
}

private struct CloudAutoConnectingView: View {
    let hostName: String
    let onShowAllHosts: () -> Void

    var body: some View {
        VStack(spacing: 16) {
            Image(systemName: "desktopcomputer")
                .font(.system(size: 36, weight: .light))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)

            VStack(spacing: 6) {
                Text(String(format: L10n.cloudAutoConnectingTitle.string, hostName))
                    .font(.headline)
                    .multilineTextAlignment(.center)
                Text(L10n.cloudAutoConnectingSubtitle.key)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }

            ProgressView()
                .controlSize(.regular)
                .padding(.top, 4)

            Button(L10n.cloudShowAllHosts.key, action: onShowAllHosts)
                .font(.callout)
                .foregroundStyle(.secondary)
                .padding(.top, 12)
                .accessibilityIdentifier("cloud.autoConnect.showAll")
        }
        .padding(.horizontal, 32)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground).ignoresSafeArea())
        .accessibilityIdentifier("cloud.autoConnecting")
    }
}

struct CloudWelcomeView: View {
    let cloud: CloudSignInModel
    let serviceSelection: ServiceSelectionContext
    var onPairSelfHosted: () -> Void = {}
    var onOpenDeveloperTools: (() -> Void)? = nil

    var body: some View {
        if cloud.isBusy {
            CloudSignInProgressView(
                phase: cloud.phase,
                onCancel: cloud.canCancelSignIn
                    ? { Task { await cloud.cancelSignIn() } }
                    : nil
            )
        } else {
            welcome
        }
    }

    private var welcome: some View {
        VStack(spacing: 0) {
            Spacer()

            VStack(spacing: 16) {
                Image("WhaleReinMark")
                    .renderingMode(.template)
                    .resizable()
                    .scaledToFit()
                    .frame(width: 64, height: 64)
                    .foregroundStyle(.primary)
                    .accessibilityHidden(true)

                Text(L10n.appName.key)
                    .font(.largeTitle.bold())
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("cloud.welcome.title")

                Text(L10n.cloudWelcomeSubtitle.key)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 300)
            }
            .padding(.horizontal, 28)

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0, surface: .cloudSignIn) }) {
                Label {
                    Text(errorKey.key)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .font(.footnote)
                .foregroundStyle(.red)
                .multilineTextAlignment(.center)
                .padding(.top, 20)
                .padding(.horizontal, 28)
                .accessibilityIdentifier("cloud.error")
            }

            Spacer()
        }
        .frame(maxWidth: 440)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            CloudWelcomeActions(
                cloud: cloud,
                onPairSelfHosted: onPairSelfHosted
            )
            .padding(.horizontal, 24)
            .padding(.bottom, 16)
            .frame(maxWidth: 440)
            .frame(maxWidth: .infinity)
        }
        .background(Color(.systemBackground).ignoresSafeArea())
        .navigationTitle("")
        .inlineNavigationTitle()
        .toolbar {
            #if ENABLE_DEV_TOOLS
            if let onOpenDeveloperTools {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(action: onOpenDeveloperTools) {
                        Image(systemName: "wrench.and.screwdriver")
                    }
                    .accessibilityLabel(Text(L10n.settingsDeveloper.key))
                    .accessibilityIdentifier("cloud.developerTools")
                }
            }
            #endif
        }
    }
}
