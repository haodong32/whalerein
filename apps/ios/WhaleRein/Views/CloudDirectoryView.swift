// Clean multi-host Cloud directory picker grouped by online/offline status.
// Invitation pairing is never offered here: in Cloud mode an account is the
// workspace and computers appear after signing in on the desktop Hub.

import SwiftUI

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccount
    let appState: AppStateBridge?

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
                    if cloud.isRefreshingDirectory {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Image(systemName: "arrow.clockwise")
                    }
                }
                .disabled(cloud.isRefreshingDirectory)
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
