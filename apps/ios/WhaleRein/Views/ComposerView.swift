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
    @Binding var showsRemoteBrowser: Bool
    @Binding var remoteBrowserSeedsDraftCards: Bool
    let intake: ComposerAttachmentIntake

    @State private var showsOptions = false
    @State private var queueExpanded = false
    @State private var previewingItem: ComposerDraftItem?
    @State private var editingQueueItem: QueueItemView?
    @State private var editingQueueText = ""
    @State private var savingQueueItemId: String?

    @MainActor
    init(
        bridge: AppStateBridge,
        hostId: String,
        sessionId: String,
        isCached: Bool = false,
        focused: Binding<Bool>,
        showsRemoteBrowser: Binding<Bool> = .constant(false),
        remoteBrowserSeedsDraftCards: Binding<Bool> = .constant(false),
        intake: ComposerAttachmentIntake? = nil
    ) {
        self.bridge = bridge
        self.hostId = hostId
        self.sessionId = sessionId
        self.isCached = isCached
        self._focused = focused
        self._showsRemoteBrowser = showsRemoteBrowser
        self._remoteBrowserSeedsDraftCards = remoteBrowserSeedsDraftCards
        self.intake = intake ?? ComposerAttachmentIntake()
    }

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }
    private var availabilityPresentation: ConversationAvailabilityPresentation {
        ConversationAvailabilityPresentation.project(
            availability: conversation?.availability,
            agentName: conversation?.agentName,
            error: conversation?.error
        )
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

    /// Ids of the live pending queue rows. Editing follows this projection, not
    /// a retained copy of the row: a started, promoted or removed item closes
    /// its edit sheet unless a save for that item is still in flight.
    private var queueItemIds: [String] {
        conversation?.queue?.items.map(\.itemId) ?? []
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
                    },
                    onEdit: { item in
                        editingQueueText = item.text
                        editingQueueItem = item
                    }
                )
            }
            if conversation != nil {
                ComposerStatusBanner(
                    actionError: bridge.conversationActionError,
                    isConfirmedOffline: availabilityPresentation.isConfirmedOffline,
                    isUnavailable: availabilityPresentation.isTerminalUnavailable,
                    offlineLabel: availabilityPresentation.offlineLabel,
                    canReconnect: conversation?.composer.canReconnect == true,
                    onDismissError: { bridge.conversationActionError = nil },
                    onReconnect: { Task { await bridge.reconnectConversation() } }
                )
            }
            if showsOptionsBar || queueCount > 0 {
                HStack(spacing: 8) {
                    if showsOptionsBar {
                        ComposerOptionsBar(bridge: bridge, hostId: hostId, sessionId: sessionId) { showsOptions = true }
                    } else {
                        Spacer(minLength: 0)
                    }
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
                showsRemoteBrowser: $showsRemoteBrowser,
                remoteBrowserSeedsDraftCards: $remoteBrowserSeedsDraftCards
            )
        }
        .onChange(of: queueCount) { _, count in
            if count == 0 { queueExpanded = false }
        }
        .onChange(of: queueItemIds) { _, itemIds in
            let reconciled = QueueEditReconciliation.reconcile(
                editingItemId: editingQueueItem?.itemId,
                savingItemId: savingQueueItemId,
                queueItemIds: itemIds
            )
            if reconciled.savingItemId != savingQueueItemId {
                savingQueueItemId = reconciled.savingItemId
            }
            if reconciled.editingItemId == nil {
                editingQueueItem = nil
            }
        }
        .onChange(of: "\(hostId)/\(sessionId)") { _, _ in
            editingQueueItem = nil
            savingQueueItemId = nil
        }
        .onChange(of: focused) { _, isFocused in
            if isFocused && queueExpanded { queueExpanded = false }
        }
        .onChange(of: bridge.composerCompletionPresentation != nil) { _, hasCompletion in
            if hasCompletion && queueExpanded { queueExpanded = false }
        }
        .onChange(of: conversation?.revision) { _, _ in
            bridge.clearStalePendingFocusIfSettled(hostId: hostId, sessionId: sessionId)
        }
        .onChange(of: bridge.pendingSessionFocus) { _, _ in
            bridge.clearStalePendingFocusIfSettled(hostId: hostId, sessionId: sessionId)
        }
        .onAppear {
            // One intake object stages every local attachment for this composer;
            // Core fences the scoped dispatch with the open generation captured
            // when the pick started.
            intake.useShellInstanceDirectory(bridge.shellInstanceDirectory)
            intake.captureTarget = { [weak bridge] in
                bridge?.captureConversationTarget(hostId: hostId, sessionId: sessionId)
            }
            intake.onStaged = { [weak bridge] upload, target in
                guard let bridge, let target else { return false }
                return await bridge.stageLocalUpload(upload, in: target)
            }
        }
        .onChange(of: bridge.shellInstanceDirectory) { _, directory in
            intake.useShellInstanceDirectory(directory)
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
        .sheet(item: $editingQueueItem) { item in
            // Hosted on the composer rather than the collapsible queue strip so
            // consuming the last queued item mid-save does not tear down the
            // presenter and discard the user's edit or error feedback.
            let isSaving = savingQueueItemId == item.itemId
            QueueEditSheet(
                text: $editingQueueText,
                isSaving: isSaving,
                errorKey: bridge.conversationActionError,
                onCancel: {
                    if savingQueueItemId == item.itemId { savingQueueItemId = nil }
                    editingQueueItem = nil
                },
                onSave: { trimmed in
                    guard savingQueueItemId == nil else { return }
                    savingQueueItemId = item.itemId
                    Task {
                        await bridge.performQueueAction(itemId: item.itemId, action: .edit, text: trimmed)
                        let settled = QueueEditReconciliation.finishSave(
                            editingItemId: editingQueueItem?.itemId,
                            savingItemId: savingQueueItemId,
                            savedItemId: item.itemId,
                            error: bridge.conversationActionError
                        )
                        savingQueueItemId = settled.savingItemId
                        if settled.editingItemId == nil {
                            editingQueueItem = nil
                        }
                    }
                }
            )
            .interactiveDismissDisabled(isSaving)
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $showsRemoteBrowser) {
            RemoteBrowserSheetView(
                bridge: bridge,
                mode: .multiSelectReference,
                seedFromDraftCards: remoteBrowserSeedsDraftCards
            )
        }
        .composerAttachmentPickers(
            intake,
            maxPhotoSelectionCount: bridge.remainingLocalImageQuota
        )
        .task(id: "\(hostId)/\(sessionId)/\(canLoadSessionModel)") {
            guard canLoadSessionModel else { return }
            await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, includeCatalog: false)
        }
        .padding(.horizontal, 16)
        .padding(.top, 6)
        .padding(.bottom, 10)
    }
}
