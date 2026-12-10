// Pending-queue presentation model.
//
// Contents, ordering and the advertised action set come from
// `ConversationSnapshot.queue`; mutations dispatch `QueueAction` to the shared
// Rust controller. Local state is limited to the edit buffer and one in-flight
// mutation.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class PendingQueueModel {
    let hostId: String
    let sessionId: String

    private(set) var freshness: QueueFreshness = .idle
    private(set) var items: [QueueItem] = []
    private(set) var running = false
    private(set) var lastMutation: QueueMutation?
    private(set) var lastMutationStatus: CommandStatus?
    private(set) var mutationErrorKey: L10nKey?
    private(set) var lastRefreshError: AppErrorCode?
    private(set) var isRefreshing = false
    private(set) var isMutating = false
    /// Whole-content edit state. `editReplacesAttachments` stays true until the
    /// user cancels or confirms, so the warning cannot disappear unnoticed.
    private(set) var editItemID: String?
    private(set) var editReplacesAttachments = false
    private(set) var editErrorKey: L10nKey?
    var editText: String = ""

    private var capabilities: SessionCapabilities?
    /// Shared Rust controller assigned by the conversation model.
    var appState: AppStateBridge?

    init(hostId: String, sessionId: String) {
        self.hostId = hostId
        self.sessionId = sessionId
    }

    var isCurrent: Bool { freshness == .current }
    var isEmptyAndCurrent: Bool { freshness == .current && items.isEmpty }
    var canRead: Bool { capabilities?.supportsQueueRead ?? false }
    var editWarningVisible: Bool { editItemID != nil && editReplacesAttachments }

    func applyCapabilities(_ next: SessionCapabilities) {
        capabilities = next
        if !next.supportsQueueRead {
            // Keep the last observation visible but explicitly not current. It
            // is never replaced by an unsupported Host's empty answer.
            freshness = .unsupported
            editItemID = nil
            editReplacesAttachments = false
        }
    }

    func supports(_ action: QueueAction) -> Bool {
        guard let capabilities else { return false }
        switch action {
        case .edit: return capabilities.supportsQueueEdit
        case .remove: return capabilities.supportsQueueRemove
        case .promote: return capabilities.supportsQueuePromote
        }
    }

    /// Project one authoritative conversation snapshot onto the queue surface.
    func apply(_ conversation: ConversationSnapshot) {
        guard conversation.session?.hostId == hostId,
              conversation.session?.sessionId == sessionId else { return }
        guard let queue = conversation.queue else {
            if conversation.queueStatus == .ready {
                freshness = .unsupported
            }
            return
        }
        items = queue.items.map(Self.item)
        running = queue.running
        if conversation.queueError != nil {
            freshness = items.isEmpty ? .unavailable : .stale
            return
        }
        if conversation.queueStatus == .loading {
            if freshness == .idle {
                freshness = .loading
            }
            return
        }
        if queue.available {
            freshness = .current
        } else {
            freshness = items.isEmpty ? .unavailable : .stale
        }
    }

    /// Replace the displayed list only with a successful, available read.
    func refresh() async {
        guard let capabilities, capabilities.supportsQueueRead else {
            freshness = .unsupported
            return
        }
        guard !isRefreshing else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        if freshness == .idle {
            freshness = .loading
        }
        guard let appState else {
            freshness = .unsupported
            return
        }
        do {
            try await appState.dispatch(.refreshQueue)
            lastRefreshError = nil
        } catch {
            lastRefreshError = Self.code(for: error)
            if lastRefreshError == .unsupportedCapability {
                freshness = .unsupported
            } else {
                freshness = items.isEmpty ? .unavailable : .stale
            }
        }
    }

    /// Targeted action for one item. A stale menu whose item disappeared still
    /// submits: the Host's native receipt, not a local guess, owns that race.
    @discardableResult
    func mutate(itemID: String, action: QueueAction, text: String = "") async -> Bool {
        guard !isMutating else { return false }
        guard supports(action) else {
            mutationErrorKey = .queueActionUnsupported
            return false
        }
        if let item = items.first(where: { $0.itemID == itemID }), !item.advertises(action) {
            mutationErrorKey = .queueActionUnavailable
            return false
        }
        isMutating = true
        defer { isMutating = false }
        guard let appState else {
            mutationErrorKey = .queueActionUnsupported
            return false
        }
        do {
                try await appState.dispatch(
                    .queueAction(
                        itemId: itemID,
                        action: Self.wireAction(action),
                        text: text.isEmpty ? nil : text
                    )
                )
                lastMutationStatus = Self.status(for: appState.conversation?.command.status)
                mutationErrorKey = nil
                await refresh()
                guard lastMutationStatus != .rejected, lastMutationStatus != .uncertain else {
                    return false
                }
                if action == .edit, editItemID == itemID {
                    clearEdit()
                }
                return true
            } catch {
                mutationErrorKey = L10nKey.errorKey(for: Self.code(for: error))
                await refresh()
                return false
            }
    }

    func withdraw(_ itemID: String) async {
        await mutate(itemID: itemID, action: .remove)
    }

    func promote(_ itemID: String) async {
        await mutate(itemID: itemID, action: .promote)
    }

    /// Start a whole-content edit. Attachments are not editable and are
    /// replaced by a confirmed edit, which the warning states before saving.
    func beginEdit(_ itemID: String) {
        guard supports(.edit),
              let item = items.first(where: { $0.itemID == itemID }) else {
            editErrorKey = .queueActionUnavailable
            return
        }
        guard item.advertises(.edit) else {
            editErrorKey = .queueActionUnavailable
            return
        }
        editItemID = itemID
        editText = item.textContent
        editReplacesAttachments = item.hasAttachments
        editErrorKey = nil
    }

    func cancelEdit() {
        clearEdit()
    }

    /// Save the whole-content replacement. Empty text is rejected locally; the
    /// Host remains the authority for every other guard.
    func submitEdit() async {
        guard let itemID = editItemID else { return }
        let text = editText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            editErrorKey = .queueEditEmpty
            return
        }
        editErrorKey = nil
        let saved = await mutate(itemID: itemID, action: .edit, text: text)
        if !saved {
            // A rejected or unconfirmed result keeps the edit buffer and the
            // reason visible instead of dropping the user's unsaved text.
            editErrorKey = mutationErrorKey ?? .queueMutationUncertain
        }
    }

    private static func item(_ view: QueueItemView) -> QueueItem {
        var blocks: [QueueBlock] = []
        if !view.text.isEmpty {
            blocks.append(.text(view.text))
        }
        for attachment in view.attachments {
            blocks.append(
                .attachment(
                    mediaType: attachment.mediaType,
                    name: attachment.name,
                    size: attachment.size,
                    available: attachment.available
                )
            )
        }
        let actions = view.actions.compactMap { action -> QueueAction? in
            switch action {
            case .edit: return .edit
            case .remove: return .remove
            case .promote: return .promote
            }
        }
        return QueueItem(
            itemID: view.itemId,
            placement: view.placement,
            deliveryID: view.deliveryId,
            blocks: blocks,
            actions: actions
        )
    }

    private static func wireAction(_ action: QueueAction) -> QueueItemAction {
        switch action {
        case .edit: return .edit
        case .remove: return .remove
        case .promote: return .promote
        }
    }

    private static func status(for status: AppCommandStatus?) -> CommandStatus {
        switch status {
        case .settled, .accepted: return .confirmed
        case .rejected: return .rejected
        case .uncertain, .submitted: return .uncertain
        case .idle, .none: return .uncertain
        }
    }

    private static func code(for error: Error) -> AppErrorCode {
        guard let error = error as? FfiError else { return .internalError }
        switch error.code {
        case .unsupported: return .unsupportedCapability
        case .timeout: return .timeout
        case .conflict: return .conflict
        default: return .internalError
        }
    }

    private func clearEdit() {
        editItemID = nil
        editText = ""
        editReplacesAttachments = false
        editErrorKey = nil
    }
}
