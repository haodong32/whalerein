// Display states for the session list: the full-screen Host overlay, the
// session-level state section below the header, and the archived-visibility
// toggle.
//
// The state values are classified in `SessionListPresentation` from Core's
// projections; these views only pick copy and actions.

import SwiftUI
import WhaleReinMobile

/// Full-screen host-area overlay, shown before any Host is selected. A failed
/// Host load is not an authoritative empty account, so it offers retry instead
/// of claiming there are no Hosts.
struct SessionHostsOverlayView: View {
    let bridge: AppStateBridge
    let presentation: SessionListHostsPresentation
    let onAddHost: (() -> Void)?
    let onRetry: () -> Void

    @ViewBuilder
    var body: some View {
        switch presentation {
        case .loading:
            hostsLoadingState
                .background(Color(.systemGroupedBackground))
        case .failed:
            hostsFailureState
                .background(Color(.systemGroupedBackground))
        case .noHosts:
            noHostsState
                .background(Color(.systemGroupedBackground))
        case .content:
            EmptyView()
        }
    }

    private var isStandaloneShell: Bool {
        bridge.shell?.serviceKind == .standalone
    }

    private var noHostsState: some View {
        ContentUnavailableView {
            Label(L10nKey.conversationNoHostsTitle.key, systemImage: "desktopcomputer")
        } description: {
            Text(
                isStandaloneShell
                    ? L10n.hostsEmpty.key
                    : L10n.hostsEmptyCloud.key
            )
        } actions: {
            if isStandaloneShell, let onAddHost {
                Button(L10n.hostsAdd.key) {
                    onAddHost()
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("sessions.addHost")
                Button(L10n.commonRetry.key) { onRetry() }
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("sessions.noHostsRetry")
            } else {
                Button(L10n.commonRetry.key) { onRetry() }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("sessions.noHostsRetry")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.noHosts")
    }

    private var hostsLoadingState: some View {
        ProgressView(L10nKey.sessionsLoading.key)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityIdentifier("sessions.hostsLoading")
    }

    /// A failed Host load is not an authoritative empty account. Surface the
    /// failure with retry instead of claiming there are no Hosts.
    private var hostsFailureState: some View {
        let code = bridge.hostsLoadError ?? .internal
        return ContentUnavailableView {
            Label(L10nKey.hostsLoadError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10n.commonRetry.key) { onRetry() }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.hostsFailed")
    }
}

/// Single owner for session-level states rendered below the header section so
/// empty/filtered/loading/error views never overlap or block taps on Agent
/// chips or the Recent / Projects picker.
struct SessionListStateSection: View {
    let bridge: AppStateBridge
    let host: HostRow?
    let hostsPresentation: SessionListHostsPresentation
    let overlay: SessionListOverlay
    let searchText: String
    let onRetry: () -> Void
    let onCreate: (HostRow) -> Void

    @ViewBuilder
    var body: some View {
        if hostsPresentation == .content, overlay != .content {
            stateContent
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    @ViewBuilder
    private var stateContent: some View {
        switch overlay {
        case .content:
            EmptyView()
        case .loading:
            ProgressView(L10nKey.sessionsLoading.key)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity)
                .accessibilityIdentifier("sessions.loading")
        case .failed:
            failureState
        case .empty:
            emptyState
        case .noEnabledAgents:
            noEnabledAgentsState
        case .filteredEmpty:
            filteredEmptyState
        case .searchEmpty:
            ContentUnavailableView.search(text: searchText)
                .frame(maxWidth: .infinity)
                .accessibilityIdentifier("sessions.searchEmpty")
        case .archivedOnly:
            archivedOnlyState
        }
    }

    private var filteredEmptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsFilteredEmpty.key, systemImage: "line.3.horizontal.decrease.circle")
        } actions: {
            Button(L10nKey.sessionsClearFilters.key) {
                Task {
                    await bridge.setSessionAgentFilter(nil)
                    await bridge.setSessionWorkspaceFilter(nil)
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("sessions.clearFilters")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.filteredEmpty")
    }

    /// Every matching session is archived and archived rows are hidden. The
    /// archive toggle reveals them without clearing the active filter.
    private var archivedOnlyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsArchivedOnly.key, systemImage: "archivebox")
        } actions: {
            Button(L10nKey.sessionsShowArchived.key) {
                bridge.setShowsArchived(true)
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("sessions.archivedOnly.showArchived")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.archivedOnly")
    }

    private var failureState: some View {
        let code = bridge.sessionList?.error
            .map { $0.code } ?? .internal
        return ContentUnavailableView {
            Label(L10nKey.commonError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10n.commonRetry.key) { onRetry() }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.failed")
    }

    private var noEnabledAgentsState: some View {
        ContentUnavailableView {
            Label {
                Text(L10nKey.sessionsNoAgentsTitle.key)
            } icon: {
                WhaleReinMarkView(size: 48)
            }
        } description: {
            Text(L10nKey.sessionsNoAgentsDetail.key)
        } actions: {
            Button(L10n.commonRetry.key) { onRetry() }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.noEnabledAgents")
    }

    private var emptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
        } description: {
            Text(L10nKey.sessionsEmpty.key)
        } actions: {
            if let host, hostIsOnline(host), bridge.canCreateSession(hostId: host.hostId) {
                Button(L10nKey.sessionsCreateTitle.key) {
                    onCreate(host)
                }
                .buttonStyle(.borderedProminent)
                Button(L10n.commonRetry.key) { onRetry() }
                    .buttonStyle(.bordered)
            } else {
                Button(L10n.commonRetry.key) { onRetry() }
                    .buttonStyle(.borderedProminent)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("sessions.empty")
    }

    private func hostIsOnline(_ host: HostRow) -> Bool {
        bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).isOnline
    }
}

/// Archived-visibility toggle shown once the Host projects archived sessions or
/// the user already revealed them.
struct SessionListArchivedSection: View {
    let showsArchived: Bool
    let archivedCount: UInt32
    let onToggle: () -> Void

    var body: some View {
        Section {
            Button {
                onToggle()
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "archivebox")
                        .font(.footnote)
                    Text(showsArchived ? L10nKey.sessionsHideArchived.key : L10nKey.sessionsShowArchived.key)
                        .font(.footnote)
                    Text(verbatim: "(\(archivedCount))")
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                    Image(systemName: showsArchived ? "chevron.up" : "chevron.down")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.tertiary)
                }
                .foregroundStyle(.secondary)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: 4, leading: 4, bottom: 4, trailing: 4))
            .accessibilityIdentifier("sessions.archivedToggle")
        }
    }
}
