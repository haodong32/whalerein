// Cloud welcome and computer directory.
//
// The primary action opens the official hosted sign-in page in the system
// sheet. Self-hosted invitation pairing stays available as the secondary path,
// and the directory distinguishes empty, authorized, eligible, offline and
// unavailable computers. Sessions only open after Core confirms the grant.

import SwiftUI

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
            Group {
                if let account = cloud.account {
                    CloudDirectoryView(cloud: cloud, account: account, appState: appState)
                } else {
                    CloudWelcomeView(
                        cloud: cloud,
                        serviceSelection: serviceSelection,
                        onPairSelfHosted: onPairSelfHosted,
                        onOpenDeveloperTools: onOpenDeveloperTools
                    )
                }
            }
            .navigationTitle(L10n.appName.key)
            .inlineNavigationTitle()
        }
    }
}

struct CloudWelcomeView: View {
    let cloud: CloudSignInModel
    let serviceSelection: ServiceSelectionContext
    var onPairSelfHosted: () -> Void = {}
    var onOpenDeveloperTools: () -> Void = {}

    var body: some View {
        if cloud.isBusy {
            CloudSignInProgressView(phase: cloud.phase)
        } else {
            welcome
        }
    }

    private var welcome: some View {
        ZStack(alignment: .bottom) {
            Color(.systemGroupedBackground)
                .ignoresSafeArea()

            VStack(spacing: 0) {
                Color.clear
                    .frame(height: 72)

                VStack(spacing: 0) {
                    Capsule()
                        .fill(.quaternary)
                        .frame(width: 36, height: 5)
                        .padding(.top, 8)
                        .padding(.bottom, 4)

                    GeometryReader { proxy in
                        ScrollView {
                            VStack(spacing: 0) {
                                brandHero
                                    .padding(.top, 18)
                                    .padding(.bottom, 32)

                                Text(L10n.cloudLoginHeadline.key)
                                    .font(.title.bold())
                                    .multilineTextAlignment(.center)
                                    .accessibilityIdentifier("cloud.welcome.title")

                                Text(L10n.cloudWelcomeSubtitle.key)
                                    .font(.body)
                                    .foregroundStyle(.secondary)
                                    .multilineTextAlignment(.center)
                                    .frame(maxWidth: 340)
                                    .padding(.top, 10)

                                if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                                    Label {
                                        Text(errorKey.key)
                                    } icon: {
                                        Image(systemName: "exclamationmark.triangle.fill")
                                    }
                                    .font(.footnote)
                                    .foregroundStyle(.red)
                                    .multilineTextAlignment(.center)
                                    .padding(.top, 18)
                                    .accessibilityIdentifier("cloud.error")
                                }

                                Spacer(minLength: 28)

                                CloudWelcomeActions(
                                    cloud: cloud,
                                    onPairSelfHosted: onPairSelfHosted
                                )

                                Text(L10n.onboardingConnectSelfHostedNote.key)
                                    .font(.caption)
                                    .foregroundStyle(.tertiary)
                                    .multilineTextAlignment(.center)
                                    .padding(.top, 24)
                                    .accessibilityIdentifier("cloud.signInNote")

                                #if DEBUG
                                Button {
                                    onOpenDeveloperTools()
                                } label: {
                                    Label(DeveloperText.title, systemImage: "wrench.and.screwdriver")
                                        .font(.footnote.weight(.medium))
                                        .foregroundStyle(.secondary)
                                }
                                .buttonStyle(.plain)
                                .padding(.top, 12)
                                .accessibilityIdentifier("cloud.developerTools")
                                #endif
                            }
                            .padding(.horizontal, 24)
                            .padding(.bottom, 38)
                            .frame(maxWidth: 480, minHeight: proxy.size.height)
                            .frame(maxWidth: .infinity)
                        }
                        .scrollBounceBehavior(.basedOnSize)
                    }
                }
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(
                    UnevenRoundedRectangle(
                        topLeadingRadius: 32,
                        bottomLeadingRadius: 0,
                        bottomTrailingRadius: 0,
                        topTrailingRadius: 32,
                        style: .continuous
                    )
                )
                .shadow(color: .black.opacity(0.14), radius: 28, y: -8)
                .frame(maxHeight: .infinity)
            }
            .ignoresSafeArea(edges: .bottom)
        }
        .toolbar(.hidden, for: .navigationBar)
    }

    private var brandHero: some View {
        VStack(spacing: 14) {
            Image("WhaleReinMark")
                .renderingMode(.template)
                .resizable()
                .scaledToFit()
                .frame(width: 74, height: 74)
                .foregroundStyle(.primary)
                .accessibilityHidden(true)
            Text(L10n.appName.key)
                .font(.title3.weight(.semibold))
                .foregroundStyle(.primary)
        }
    }


}

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccount
    let appState: AppStateBridge?

    var body: some View {
        List {
            Section {
                VStack(alignment: .leading, spacing: 4) {
                    Text(String(format: L10n.cloudSignedInAs.string, account.email))
                        .font(.callout)
                        .accessibilityIdentifier("cloud.account")
                    Text(account.workspaceId)
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                }
                if cloud.logoutPending {
                    Text(L10n.cloudSignOutPending.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("cloud.logoutPending")
                }
            }

            Section(L10n.cloudDirectoryTitle.key) {
                directoryContent
            }

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                Section {
                    Text(errorKey.key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("cloud.error")
                }
            }

            Section {
                Button(role: .destructive) {
                    Task { await cloud.signOut() }
                } label: {
                    Text(L10n.cloudSignOut.key)
                }
                .accessibilityIdentifier("cloud.signOut")
            }
        }
        .refreshable {
            await cloud.refreshDirectory()
        }
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    Task { await cloud.refreshDirectory() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .accessibilityLabel(L10n.cloudRefresh.key)
                .accessibilityIdentifier("cloud.refresh")
            }
        }
    }

    @ViewBuilder
    private var directoryContent: some View {
        switch cloud.directory {
        case .idle, .loading:
            HStack(spacing: 8) {
                ProgressView()
                Text(L10n.commonLoading.key)
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("cloud.directory.loading")
        case .empty:
            VStack(alignment: .leading, spacing: 6) {
                Text(L10n.cloudDirectoryEmptyTitle.key)
                    .font(.headline)
                Text(L10n.cloudDirectoryEmptyBody.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("cloud.directory.empty")
        case .unavailable(let code):
            VStack(alignment: .leading, spacing: 6) {
                Text(L10n.cloudDirectoryUnavailableTitle.key)
                    .font(.headline)
                    .accessibilityIdentifier("cloud.directory.unavailable")
                Text(L10nKey.errorKey(for: code).key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Button(L10n.cloudRefresh.key) {
                    Task { await cloud.refreshDirectory() }
                }
                .accessibilityIdentifier("cloud.directory.retry")
            }
        case .loaded(let hosts):
            let shortIdCounts = hosts.reduce(into: [String: Int]()) { counts, host in
                counts[host.shortHostId, default: 0] += 1
            }
            ForEach(hosts) { host in
                let shortId = host.shortHostId
                CloudDirectoryHostRow(
                    cloud: cloud,
                    host: host,
                    hostIdLabel: shortIdCounts[shortId] == 1 ? shortId : host.hostId,
                    appState: appState
                )
            }
        }
    }
}
