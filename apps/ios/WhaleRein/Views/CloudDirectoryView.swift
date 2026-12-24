// Clean multi-host Cloud directory picker grouped by online/offline status.
// Invitation pairing is never offered here: in Cloud mode an account is the
// workspace and computers appear after signing in on the desktop Hub.

import SwiftUI
import WhaleReinMobile

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccountProfile
    let appState: AppStateBridge?

    /// One confirmation surface for both destructive directory actions: sign-out
    /// and removing an offline computer. A single alert state keeps the two
    /// prompts on one presentation path instead of chaining alert modifiers.
    private enum DirectoryPrompt: Identifiable {
        case signOut
        case removeHost(CloudDirectoryHostEntry)

        var id: String {
            switch self {
            case .signOut: return "signOut"
            case .removeHost(let host): return "removeHost-\(host.hostId)"
            }
        }

        var title: String {
            switch self {
            case .signOut: return L10n.settingsSignOutConfirmTitle.string
            case .removeHost: return L10n.cloudHostRemoveConfirmTitle.string
            }
        }
    }

    @State private var prompt: DirectoryPrompt?

    var body: some View {
        directoryContent
            .toolbar {
                ToolbarItemGroup(placement: .topBarTrailing) {
                    Button {
                        Task { await cloud.directory.refreshDirectory() }
                    } label: {
                        if cloud.directory.isRefreshing {
                            ProgressView()
                                .controlSize(.small)
                        } else {
                            Image(systemName: "arrow.clockwise")
                        }
                    }
                    .disabled(cloud.directory.isRefreshing)
                    .accessibilityLabel(L10n.cloudRefresh.key)
                    .accessibilityIdentifier("cloud.refresh")

                    Menu {
                        Text(verbatim: account.email)
                        Divider()
                        Button {
                            cloud.directory.openDevicesSheet()
                        } label: {
                            Label(L10n.cloudManageDevices.key, systemImage: "iphone.and.arrow.forward")
                        }
                        .accessibilityIdentifier("cloud.manageDevices")
                        Button(role: .destructive) {
                            prompt = .signOut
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
            .cloudDevicesSheet(cloud)
            .alert(
                prompt?.title ?? "",
                isPresented: Binding(
                    get: { prompt != nil },
                    set: { presented in
                        if !presented { prompt = nil }
                    }
                ),
                presenting: prompt
            ) { active in
                switch active {
                case .signOut:
                    Button(L10n.commonCancel.key, role: .cancel) { prompt = nil }
                    Button(L10n.cloudSignOut.key, role: .destructive) {
                        prompt = nil
                        Task { await cloud.signOut() }
                    }
                case .removeHost(let host):
                    Button(L10n.commonCancel.key, role: .cancel) { prompt = nil }
                    Button(L10n.cloudHostRemove.key, role: .destructive) {
                        prompt = nil
                        Task { await cloud.directory.removeHost(host) }
                    }
                }
            } message: { active in
                switch active {
                case .signOut:
                    Text(L10n.settingsSignOutConfirmMessage.string)
                case .removeHost:
                    Text(L10n.cloudHostRemoveConfirmMessage.string)
                }
            }
    }

    @ViewBuilder
    private var directoryContent: some View {
        switch cloud.directory.state {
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
                        Task { await cloud.directory.refreshDirectory() }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(cloud.directory.isRefreshing)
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
                        Task { await cloud.directory.refreshDirectory() }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(cloud.directory.isRefreshing)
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
                    if let errorKey = cloud.directory.errorKey {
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

    private func loadedList(hosts: [CloudDirectoryHostEntry]) -> some View {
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
        let onlineHosts = hosts.filter(\.online)
        let offlineHosts = hosts.filter { !$0.online }

        return List {
            if cloud.logoutPending {
                Section {
                    Label(L10n.cloudSignOutPending.key, systemImage: "clock")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("cloud.logoutPending")
                }
            }

            if let errorKey = cloud.directory.errorKey {
                Section {
                    VStack(alignment: .leading, spacing: 10) {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("cloud.error")
                        if cloud.errorCode == .deviceQuotaExceeded {
                            Button(L10n.cloudManageDevices.key) {
                                cloud.directory.openDevicesSheet()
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
                            onRequestRemove: { prompt = .removeHost($0) },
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
                            onRequestRemove: { prompt = .removeHost($0) },
                            appState: appState
                        )
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(role: .destructive) {
                                prompt = .removeHost(host)
                            } label: {
                                Label(L10n.cloudHostRemove.key, systemImage: "trash")
                            }
                            .disabled(cloud.directory.removingHostId != nil)
                        }
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await cloud.directory.refreshDirectory()
        }
    }
}
