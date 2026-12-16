// Cloud welcome and computer directory.
//
// The primary action opens the official hosted sign-in page in the system
// sheet. Self-hosted invitation pairing stays available as the secondary path,
// and the directory distinguishes empty, authorized, eligible, offline and
// unavailable computers. Sessions only open after Core confirms the grant.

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
                        onShowAllHosts: { cloud.showAllHosts() }
                    )
                    .navigationTitle("")
                    .inlineNavigationTitle()
                } else {
                    CloudDirectoryView(
                        cloud: cloud,
                        account: account,
                        appState: appState,
                        onPairSelfHosted: onPairSelfHosted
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
            CloudSignInProgressView(phase: cloud.phase)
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

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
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
            #if DEBUG
            if let onOpenDeveloperTools {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(action: onOpenDeveloperTools) {
                        Image(systemName: "wrench.and.screwdriver")
                    }
                    .accessibilityLabel(Text(DeveloperText.title))
                    .accessibilityIdentifier("cloud.developerTools")
                }
            }
            #endif
        }
    }
}

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccount
    let appState: AppStateBridge?
    var onPairSelfHosted: () -> Void = {}

    var body: some View {
        List {
            if cloud.logoutPending {
                Section {
                    Label(L10n.cloudSignOutPending.key, systemImage: "clock")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("cloud.logoutPending")
                }
            }

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                Section {
                    Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("cloud.error")
                }
            }

            directorySections

            Section {
                Button(action: onPairSelfHosted) {
                    Label(L10n.cloudPairSelfHosted.key, systemImage: "qrcode")
                }
                .accessibilityIdentifier("cloud.directory.pairSelfHosted")
            }
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await cloud.refreshDirectory()
        }
        .toolbar {
            ToolbarItemGroup(placement: .topBarTrailing) {
                Button {
                    Task { await cloud.refreshDirectory() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .accessibilityLabel(L10n.cloudRefresh.key)
                .accessibilityIdentifier("cloud.refresh")

                Menu {
                    Text(verbatim: account.email)
                    Divider()
                    Button(role: .destructive) {
                        Task { await cloud.signOut() }
                    } label: {
                        Label(L10n.cloudSignOut.key, systemImage: "rectangle.portrait.and.arrow.right")
                    }
                    .accessibilityIdentifier("cloud.signOut")
                } label: {
                    Image(systemName: "person.crop.circle")
                }
                .accessibilityLabel(Text(account.email))
                .accessibilityIdentifier("cloud.account")
            }
        }
    }

    @ViewBuilder
    private var directorySections: some View {
        switch cloud.directory {
        case .idle, .loading:
            Section {
                HStack(spacing: 10) {
                    ProgressView()
                    Text(L10n.commonLoading.key)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("cloud.directory.loading")
            }
        case .empty:
            Section {
                VStack(alignment: .leading, spacing: 10) {
                    Label(L10n.cloudDirectoryEmptyTitle.key, systemImage: "desktopcomputer")
                        .font(.headline)
                    Text(L10n.cloudDirectoryEmptyBody.key)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    Button {
                        Task { await cloud.refreshDirectory() }
                    } label: {
                        Label(L10n.cloudRefresh.key, systemImage: "arrow.clockwise")
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .padding(.top, 2)
                }
                .padding(.vertical, 6)
                .accessibilityIdentifier("cloud.directory.empty")
            }
        case .unavailable(let code):
            Section {
                VStack(alignment: .leading, spacing: 8) {
                    Text(L10n.cloudDirectoryUnavailableTitle.key)
                        .font(.headline)
                        .accessibilityIdentifier("cloud.directory.unavailable")
                    Text(L10nKey.errorKey(for: code).key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    Button(L10n.cloudRefresh.key) {
                        Task { await cloud.refreshDirectory() }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .accessibilityIdentifier("cloud.directory.retry")
                }
                .padding(.vertical, 4)
            }
        case .loaded(let hosts):
            let shortIdCounts = hosts.reduce(into: [String: Int]()) { counts, host in
                counts[host.shortHostId, default: 0] += 1
            }
            let onlineHosts = hosts.filter(CloudSignInModel.isHostOnline)
            let offlineHosts = hosts.filter { !CloudSignInModel.isHostOnline($0) }
            if !onlineHosts.isEmpty {
                Section(L10n.cloudHostOnline.key) {
                    ForEach(onlineHosts) { host in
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
            if !offlineHosts.isEmpty {
                Section(L10n.cloudHostOffline.key) {
                    ForEach(offlineHosts) { host in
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
    }
}
