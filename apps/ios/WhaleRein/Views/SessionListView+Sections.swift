// Empty/loading overlay, Agent headers, and folder groups for SessionListView.

import SwiftUI
import WhaleReinMobile

extension SessionListView {
    @ViewBuilder
    var emptyOrLoadingOverlay: some View {
        if bridge.sessionRows.isEmpty {
            if bridge.sessionList?.status == .loading || bridge.sessionList == nil {
                ProgressView(L10n.sessionsLoading.key)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("sessions.loading")
            } else if bridge.sessionList?.status == .failed {
                let code = bridge.sessionList?.error.map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
                ContentUnavailableView {
                    Label(L10n.commonError.key, systemImage: "exclamationmark.triangle")
                } description: {
                    Text(L10nKey.errorKey(for: code).key)
                } actions: {
                    Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                }
            } else if isSearching {
                ContentUnavailableView.search(text: searchText)
            } else if !hasArchivedControl {
                ContentUnavailableView {
                    Label(L10n.conversationNoSessionsTitle.key, systemImage: "bubble.left.and.bubble.right")
                } description: {
                    Text(L10n.sessionsEmpty.key)
                } actions: {
                    if let host, isHostOnline, bridge.canCreateSession(hostId: host.hostId) {
                        Button(L10n.sessionsCreateTitle.key) {
                            openCreateSheet(for: host)
                        }
                        .buttonStyle(.borderedProminent)
                    }
                    Button(L10n.commonRetry.key) { Task { await onRefresh() } }
                }
            }
        }
    }

    func agentHeader(_ section: AgentSessionSection) -> some View {
        HStack(spacing: 7) {
            Circle()
                .fill(section.isOnline ? Color.green : Color(.tertiaryLabel))
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text(verbatim: section.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(section.isOnline ? Color(.label) : .secondary)
            Spacer()
            if !section.isOnline {
                Text(L10n.sessionsAgentOffline.key)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .textCase(nil)
        .accessibilityIdentifier("sessions.agent.\(section.id)")
    }

    func folderGroup(_ folder: SessionFolderGroup, agentId: String?, isOnline: Bool) -> some View {
        DisclosureGroup(isExpanded: expansionBinding(folder)) {
            ForEach(bridge.rows(in: folder)) { session in
                sessionNavigationRow(session, showContext: false)
            }
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "folder")
                    .foregroundStyle(Color.accentColor)
                Text(verbatim: folder.name)
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer(minLength: 4)
                Text(verbatim: "\(folder.sessions.count)")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("sessions.folder.toggle.\(folder.id)")
        }
        .tint(.secondary)
        .swipeActions(edge: .leading, allowsFullSwipe: false) {
            if isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    triggerCreate(hostId: host.hostId, agentId: agentId, folder: folder)
                } label: {
                    Label(L10n.sessionsCreateTitle.key, systemImage: "plus")
                }
                .tint(.accentColor)
            }
        }
        .contextMenu {
            if isOnline, let host, bridge.canCreateSession(hostId: host.hostId) {
                Button(L10n.sessionsCreateTitle.key) {
                    triggerCreate(hostId: host.hostId, agentId: agentId, folder: folder)
                }
            }
        }
    }

    func triggerCreate(hostId: String, agentId: String?, folder: SessionFolderGroup) {
        if let agentId {
            SessionCreateMemory.save(hostId: hostId, agentId: agentId, cwd: folder.path)
            onQuickCreate(agentId, folder.path ?? "", folder.name)
        } else {
            createContext = SessionCreateContext(hostId: hostId, agentId: nil, cwd: folder.path)
        }
    }

    func openCreateSheet(for host: HostRow) {
        let remembered = SessionCreateMemory.load(hostId: host.hostId)
        createContext = SessionCreateContext(
            hostId: host.hostId,
            agentId: remembered?.agentId,
            cwd: remembered?.cwd ?? bridge.recentSessionFolders.compactMap(\.path).first
        )
    }
}
