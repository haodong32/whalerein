// Presentation owner for one non-image attachment card.
//
// Core owns the download destination and the verified local copy: the card only
// asks Core to ensure the content key is cached (manual request, because a file
// is not prefetched automatically), resolves the transfer by stable cache key
// and turns a tap into one presentation request. The view renders the model and
// forwards taps; no shell-side staging path exists any more.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class AttachmentThumbnailModel {
    /// Where a tap should take the reader. The owning view presents it; the
    /// model has already resolved which local copy is usable.
    enum OpenRequest: Equatable {
        case quickLook(URL)
        case textSheet(URL)
    }

    private(set) var attachmentRef: String
    /// Stable Host content key; empty for an old Host that predates it.
    let cacheKey: String
    let hostId: String
    let sessionId: String
    private(set) var mediaType: String
    private(set) var name: String
    private(set) var size: UInt64
    private(set) var available: Bool
    /// Core-hydrated local copy path for an already-cached attachment.
    private(set) var localPath: String?

    private let bridge: AppStateBridge?
    private let fileManager: FileManager
    private let session: SessionRef

    /// Whether the verified local copy is still on disk. Refreshed off the
    /// render path whenever the transfer's verified path changes.
    private(set) var localFileExists = false
    /// The verified path the cached existence answer describes. Until it matches
    /// the current verified path the card treats a Core-verified copy as usable,
    /// so it never flashes "unavailable" for a file that is already on disk.
    private var checkedPath: String?
    /// A download this card started failed before Core reported a transfer
    /// state (for example the dispatch itself).
    private(set) var localError = false
    #if DEBUG
    var ensureOverride: (() async throws -> Void)?
    #endif

    init(
        bridge: AppStateBridge?,
        hostId: String,
        sessionId: String,
        mediaType: String,
        name: String,
        size: UInt64,
        available: Bool,
        attachmentRef: String,
        cacheKey: String = "",
        localPath: String? = nil,
        fileManager: FileManager = .default
    ) {
        self.bridge = bridge
        self.hostId = hostId
        self.sessionId = sessionId
        self.mediaType = mediaType
        self.name = name
        self.size = size
        self.available = available
        self.attachmentRef = attachmentRef
        self.cacheKey = cacheKey
        self.localPath = localPath
        self.fileManager = fileManager
        self.session = SessionRef(hostId: hostId, sessionId: sessionId)
    }

    /// Refresh mutable occurrence fields in place when a history reload issues
    /// a new capability handle for the same stable content key, so an open
    /// Quick Look or text preview sheet stays presented.
    func updateOccurrence(
        attachmentRef: String,
        mediaType: String,
        name: String,
        size: UInt64,
        available: Bool,
        localPath: String? = nil
    ) {
        self.attachmentRef = attachmentRef
        self.mediaType = mediaType
        self.name = name
        self.size = size
        self.available = available
        self.localPath = localPath
    }

    // MARK: - Transfer projection

    /// The stable key Core uses for this content; the occurrence reference is
    /// only a fallback for an old Host.
    var transferKey: String {
        cacheKey.isEmpty ? attachmentRef : cacheKey
    }

    /// The live transfer Core reports for this attachment, if any.
    var transfer: AttachmentTransfer? {
        bridge?.attachmentTransfer(for: session, cacheKey: transferKey)
            ?? bridge?.attachmentTransfer(for: session, ref: attachmentRef)
    }

    /// The verified local path reported by Core, whether or not the file still
    /// exists on disk.
    var verifiedURL: URL? {
        if let transfer, transfer.state == .completed, transfer.verified,
           let path = transfer.localPath, !path.isEmpty {
            return URL(fileURLWithPath: path)
        }
        if let localPath, !localPath.isEmpty {
            return URL(fileURLWithPath: localPath)
        }
        return nil
    }

    /// The verified path identity used to refresh `localFileExists` off the
    /// render path.
    var verifiedPath: String? {
        verifiedURL?.path
    }

    var isDownloading: Bool {
        transfer?.state == .queued || transfer?.state == .running
    }

    var progressFraction: Double {
        guard let transfer, transfer.total > 0 else { return 0 }
        return min(max(Double(transfer.received) / Double(transfer.total), 0), 1)
    }

    var progressValue: String {
        guard isDownloading, let transfer else { return "" }
        return AttachmentCardPresentation.progressValue(
            received: transfer.received,
            total: transfer.total
        )
    }

    /// The local copy a tap can open, or nil while it is missing or unverified.
    var openableURL: URL? {
        guard let url = verifiedURL, localCopyUsable else { return nil }
        return url
    }

    private var localCopyUsable: Bool {
        guard let path = verifiedPath else { return false }
        return checkedPath == path ? localFileExists : true
    }

    var failureMessage: String? {
        AttachmentCardPresentation.failureMessage(
            state: transfer?.state,
            error: transfer?.error,
            localError: localError
        )
    }

    var unavailableMessage: String? {
        AttachmentCardPresentation.unavailableMessage(
            available: available,
            localVerified: verifiedURL != nil,
            localFileExists: localCopyUsable
        )
    }

    var isUnavailable: Bool {
        unavailableMessage != nil
    }

    // MARK: - Card presentation

    var displayName: String {
        AttachmentCardPresentation.displayName(name)
    }

    var isImage: Bool {
        AttachmentCardPresentation.isImage(mediaType: mediaType)
    }

    var isText: Bool {
        AttachmentCardPresentation.isText(name: name, mediaType: mediaType)
    }

    var accessibilityLabelText: String {
        AttachmentCardPresentation.accessibilityLabel(
            name: name,
            failure: failureMessage,
            unavailable: unavailableMessage,
            isDownloading: isDownloading
        )
    }

    var accessibilityHintText: String {
        AttachmentCardPresentation.accessibilityHint(
            isDownloading: isDownloading,
            unavailable: unavailableMessage
        )
    }

    // MARK: - Local file I/O

    /// Re-checks the verified local copy off the main actor. Called from the
    /// view's `.task(id:)`, never during render.
    func refreshLocalFileExistence() async {
        guard let path = verifiedPath else {
            localFileExists = false
            checkedPath = nil
            return
        }
        let exists = await Task.detached(priority: .utility) {
            FileManager.default.fileExists(atPath: path)
        }.value
        // The transfer may have moved on while the check ran; keep the result
        // only when it still describes the current verified copy.
        guard verifiedPath == path else { return }
        localFileExists = exists
        checkedPath = path
    }

    // MARK: - Actions

    /// Resolves a tap into the one presentation the view should perform.
    /// Cancellation and download starts happen here; opening a local copy is
    /// returned to the view because presenting it is a UI concern.
    func activate() -> OpenRequest? {
        let action = AttachmentCardPresentation.action(
            isDownloading: isDownloading,
            localVerified: verifiedURL != nil,
            localFileExists: localCopyUsable,
            sourceAvailable: available
        )
        switch action {
        case .cancelDownload:
            bridge?.dispatchIgnoringFailure(
                .cancelAttachment(session: session, attachmentRef: attachmentRef)
            )
            return nil
        case .openLocalCopy:
            guard let url = openableURL else { return nil }
            return isText ? .textSheet(url) : .quickLook(url)
        case .download, .redownloadMissingLocalCopy:
            Task { await download(manual: true) }
            return nil
        case nil:
            return nil
        }
    }

    /// Asks Core to keep this attachment in its verified cache.
    ///
    /// A file card is an explicit user request, so it bypasses the automatic
    /// tier budget; Core still owns the destination, the file name, the
    /// verification and the LRU budget.
    func download(manual: Bool = true) async {
        guard let bridge else { return }
        localError = false
        do {
            #if DEBUG
            if let ensureOverride {
                try await ensureOverride()
            } else {
                try await ensure(cache: bridge, manual: manual)
            }
            #else
            try await ensure(cache: bridge, manual: manual)
            #endif
            bridge.refresh(.attachments)
            await refreshLocalFileExistence()
        } catch {
            localError = true
        }
    }

    private func ensure(cache bridge: AppStateBridge, manual: Bool) async throws {
        try await bridge.dispatch(.ensureAttachmentCached(
            session: session,
            cacheKey: cacheKey,
            attachmentRef: attachmentRef,
            mediaType: mediaType,
            name: name,
            size: size,
            networkTier: NetworkTierMonitor.shared.tier,
            manual: manual
        ))
    }
}
