// Single-bar composer: attachment picker chrome, status banner, options row,
// queue strip and the input pill. Layout only; state comes from Core.

import SwiftUI
import WhaleReinMobile

struct ComposerView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    var isCached: Bool = false
    @Binding var focused: Bool

    @State private var showsOptions = false
    @State private var queueExpanded = false
    @State private var showsRemoteBrowser = false
    @State private var previewingItem: ComposerDraftItem?
    @State private var intake = ComposerAttachmentIntake()

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }
    private var isOffline: Bool {
        guard let availability = conversation?.availability else { return false }
        return availability != .live
    }
    /// Confirmed offline only: the transient reconnect window is a passive
    /// readout in the navigation subtitle, not a composer action.
    private var isConfirmedOffline: Bool {
        switch conversation?.availability {
        case .hostOffline, .agentOffline, .unavailable:
            return true
        default:
            return false
        }
    }
    private var canLoadSessionModel: Bool {
        conversation?.availability == .live && conversation?.composer.canSelectModel == true
    }

    private var showsOptionsBar: Bool {
        if conversation?.composer.canSelectModel == true { return true }
        guard let mgmt = bridge.sessionManagement,
              mgmt.session?.hostId == hostId,
              mgmt.session?.sessionId == sessionId
        else { return false }
        return mgmt.picker?.effective != nil
            || mgmt.effectiveModel != nil
            || mgmt.selection.status == .submitting
            || mgmt.sessionModelStatus == .loading
            || mgmt.catalogStatus == .loading
    }

    private var queueCount: Int {
        conversation?.queue?.items.count ?? 0
    }

    var body: some View {
        VStack(spacing: 6) {
            if conversation != nil {
                PendingInputSlotView(bridge: bridge)
            }
            if queueCount > 0 && queueExpanded {
                PendingQueueStrip(
                    bridge: bridge,
                    initialExpanded: true,
                    onToggleExpanded: {
                        withAnimation(.snappy(duration: 0.2)) { queueExpanded = false }
                    }
                )
            }
            if conversation != nil {
                ComposerStatusBanner(
                    actionError: bridge.conversationActionError,
                    isConfirmedOffline: isConfirmedOffline,
                    isUnavailable: conversation?.availability == .unavailable,
                    offlineLabel: offlineLabel,
                    canReconnect: conversation?.composer.canReconnect == true,
                    onDismissError: { bridge.conversationActionError = nil },
                    onReconnect: { Task { await bridge.reconnectConversation() } }
                )
            }
            let activeSkill = bridge.activeDraftSkillName?.trimmingCharacters(in: .whitespacesAndNewlines)
            let hasActiveSkill = activeSkill?.isEmpty == false
            if showsOptionsBar || hasActiveSkill || queueCount > 0 {
                HStack(spacing: 8) {
                    if showsOptionsBar {
                        ComposerOptionsBar(bridge: bridge, hostId: hostId, sessionId: sessionId) { showsOptions = true }
                    }
                    if let activeSkill, !activeSkill.isEmpty {
                        activeSkillChip(activeSkill)
                    }
                    Spacer(minLength: 0)
                    if queueCount > 0 {
                        PendingQueuePill(count: queueCount, expanded: $queueExpanded)
                    }
                }
            }
            ComposerInputRowView(
                bridge: bridge,
                hostId: hostId,
                sessionId: sessionId,
                focused: $focused,
                intake: intake,
                previewingItem: $previewingItem,
                showsRemoteBrowser: $showsRemoteBrowser
            )
        }
        .onChange(of: queueCount) { _, count in
            if count == 0 { queueExpanded = false }
        }
        .onChange(of: conversation?.revision) { _, _ in
            bridge.clearStalePendingFocusIfSettled(hostId: hostId, sessionId: sessionId)
        }
        .onChange(of: bridge.pendingSessionFocus) { _, _ in
            bridge.clearStalePendingFocusIfSettled(hostId: hostId, sessionId: sessionId)
        }
        .onAppear {
            // One intake object stages every local attachment for this composer;
            // the callback forwards only the staged path to Core.
            intake.onStaged = { [bridge] upload in
                bridge.stageLocalUpload(upload)
            }
        }
        .sheet(isPresented: $showsOptions) {
            ComposerOptionsView(
                bridge: bridge,
                hostId: hostId,
                sessionId: sessionId,
                source: .active
            )
        }
        .sheet(item: $previewingItem) { item in
            ComposerDraftPreviewSheet(item: item)
        }
        .sheet(isPresented: $showsRemoteBrowser) {
            RemoteBrowserSheetView(bridge: bridge, mode: .multiSelectReference)
        }
        .composerAttachmentPickers(intake)
        .task(id: "\(hostId)/\(sessionId)/\(canLoadSessionModel)") {
            guard canLoadSessionModel else { return }
            await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, includeCatalog: false)
        }
        .padding(.horizontal, 16)
        .padding(.top, 6)
        .padding(.bottom, 10)
    }

    private func activeSkillChip(_ skill: String) -> some View {
        HStack(spacing: 4) {
            Text(verbatim: skill)
                .font(.caption.monospaced().weight(.medium))
                .lineLimit(1)
            Button {
                bridge.clearActiveSkill()
            } label: {
                Image(systemName: "xmark")
                    .font(.caption2.weight(.bold))
            }
            .buttonStyle(.plain)
            .accessibilityLabel(
                String(format: L10nKey.composerDraftRemove.string, skill)
            )
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(Color.accentColor.opacity(0.14), in: Capsule())
    }

    private var offlineLabel: String {
        guard let conversation else { return L10nKey.conversationConnectionOffline.string }
        switch conversation.availability {
        case .agentOffline:
            let name = conversation.agentName?.trimmingCharacters(in: .whitespacesAndNewlines)
            if let name, !name.isEmpty {
                return "\(name) \(L10nKey.sessionsAgentOffline.string)"
            }
            return L10nKey.conversationOfflineAgent.string
        case .hostOffline:
            return L10nKey.conversationOfflineHost.string
        case .unavailable:
            guard let error = conversation.error else {
                return L10nKey.conversationConnectionTerminal.string
            }
            return error.code.errorKey.string
        default:
            return L10nKey.conversationConnectionOffline.string
        }
    }
}
