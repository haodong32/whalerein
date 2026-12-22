// Clean multi-host Cloud directory picker grouped by online/offline status.
// Invitation pairing is never offered here: in Cloud mode an account is the
// workspace and computers appear after signing in on the desktop Hub.

import SwiftUI

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccount
    let appState: AppStateBridge?

    var body: some View {
        directoryContent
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
                        Button {
                            cloud.openDevicesSheet()
                        } label: {
                            Label(L10n.cloudManageDevices.key, systemImage: "iphone.and.arrow.forward")
                        }
                        .accessibilityIdentifier("cloud.manageDevices")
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
            .sheet(
                isPresented: Binding(
                    get: { cloud.isPresentingDevicesSheet },
                    set: { presented in
                        cloud.isPresentingDevicesSheet = presented
                        if !presented {
                            cloud.pendingConnectHostAfterDeviceRemoval = nil
                        }
                    }
                )
            ) {
                CloudDevicesSheet(cloud: cloud)
            }
    }

    @ViewBuilder
    private var directoryContent: some View {
        switch cloud.directory {
        case .loaded(let hosts):
            loadedList(hosts: hosts)
        case .idle, .loading:
            nonListSurface {
                ProgressView(L10n.commonLoading.key)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("cloud.directory.loading")
            }
        case .empty:
            nonListSurface {
                ContentUnavailableView {
                    Label(L10n.cloudDirectoryEmptyTitle.key, systemImage: "desktopcomputer")
                } description: {
                    Text(L10n.cloudDirectoryEmptyBody.key)
                } actions: {
                    Button(L10n.cloudRefresh.key) {
                        Task { await cloud.refreshDirectory() }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(cloud.isRefreshingDirectory)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("cloud.directory.empty")
            }
        case .unavailable(let code):
            nonListSurface {
                ContentUnavailableView {
                    Label(L10n.cloudDirectoryUnavailableTitle.key, systemImage: "exclamationmark.triangle")
                } description: {
                    Text(L10nKey.errorKey(for: code).key)
                } actions: {
                    Button(L10n.cloudRefresh.key) {
                        Task { await cloud.refreshDirectory() }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(cloud.isRefreshingDirectory)
                    .accessibilityIdentifier("cloud.directory.retry")
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("cloud.directory.unavailable")
            }
        }
    }

    @ViewBuilder
    private func nonListSurface<Content: View>(@ViewBuilder content: () -> Content) -> some View {
        VStack(spacing: 0) {
            if hasStatusNotices {
                VStack(alignment: .leading, spacing: 8) {
                    if cloud.logoutPending {
                        Label(L10n.cloudSignOutPending.key, systemImage: "clock")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("cloud.logoutPending")
                    }
                    if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("cloud.error")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 16)
                .padding(.vertical, 12)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
                .padding(.horizontal, 16)
                .padding(.top, 8)
            }
            content()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var hasStatusNotices: Bool {
        cloud.logoutPending || cloud.errorCode != nil
    }

    private func loadedList(hosts: [CloudDirectoryHost]) -> some View {
        let shortIdCounts = hosts.reduce(into: [String: Int]()) { counts, host in
            counts[host.shortHostId, default: 0] += 1
        }
        let duplicateNames = Set(
            hosts.reduce(into: [String: Int]()) { counts, host in
                counts[host.displayName, default: 0] += 1
            }
            .filter { $0.value > 1 }
            .keys
        )
        let onlineHosts = hosts.filter(CloudSignInModel.isHostOnline)
        let offlineHosts = hosts.filter { !CloudSignInModel.isHostOnline($0) }

        return List {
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
                    VStack(alignment: .leading, spacing: 10) {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("cloud.error")
                        if cloud.errorCode == .deviceQuotaExceeded {
                            Button(L10n.cloudManageDevices.key) {
                                cloud.openDevicesSheet()
                            }
                            .font(.footnote.weight(.medium))
                            .accessibilityIdentifier("cloud.error.manageDevices")
                        }
                    }
                }
            }

            if !onlineHosts.isEmpty {
                Section(L10n.cloudHostOnline.key) {
                    ForEach(onlineHosts) { host in
                        let shortId = host.shortHostId
                        CloudDirectoryHostRow(
                            cloud: cloud,
                            host: host,
                            hostIdLabel: shortIdCounts[shortId] == 1 ? shortId : host.hostId,
                            showDisambiguator: duplicateNames.contains(host.displayName),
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
                            showDisambiguator: duplicateNames.contains(host.displayName),
                            appState: appState
                        )
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                Task { await cloud.removeHost(host) }
                            } label: {
                                Label(L10n.cloudHostRemove.key, systemImage: "trash")
                            }
                            .disabled(cloud.removingHostId != nil)
                        }
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await cloud.refreshDirectory()
        }
    }
}
