// Presentation owner for one attachment card.
//
// The card used to run its local-file existence check synchronously from
// `body` and created the staging directory plus started the download from view
// code. This model owns that state instead: it resolves the transfer Core
// reports, caches whether the verified local copy still exists on disk,
// prepares the staging directory when a download starts, and turns a tap into
// one presentation request. The view only renders the model and forwards taps.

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

    let attachmentRef: String
    let hostId: String
    let sessionId: String
    let mediaType: String
    let name: String
    let size: UInt64
    let available: Bool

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
    /// state (for example staging-directory creation or the dispatch itself).
    private(set) var localError = false
    #if DEBUG
    var beginDownloadOverride: (() async throws -> Void)?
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
        self.fileManager = fileManager
        self.session = SessionRef(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Transfer projection

    /// The live transfer Core reports for this attachment, if any.
    var transfer: AttachmentTransfer? {
        bridge?.attachmentTransfer(for: session, ref: attachmentRef)
    }

    /// The verified local path reported by Core, whether or not the file still
    /// exists on disk.
    var verifiedURL: URL? {
        guard let transfer, transfer.state == .completed, transfer.verified,
              let path = transfer.localPath, !path.isEmpty
        else { return nil }
        return URL(fileURLWithPath: path)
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
            Task { await download(overwrite: true) }
            return nil
        case nil:
            return nil
        }
    }

    /// Starts one attachment download into this attachment's staging slot.
    func download(overwrite: Bool) async {
        guard let bridge else { return }
        localError = false
        do {
            let base = try AppStorageLocations.attachmentStagingDirectory(
                in: bridge.shellInstanceDirectory,
                hostId: hostId,
                sessionId: sessionId,
                fileManager: fileManager
            )
            let staging = base.appendingPathComponent(
                AppStorageLocations.attachmentSlot(for: attachmentRef),
                isDirectory: true
            )
            try fileManager.createDirectory(at: staging, withIntermediateDirectories: true)
            #if DEBUG
            if let beginDownloadOverride {
                try await beginDownloadOverride()
            } else {
                try await beginDownload(
                    bridge: bridge,
                    destination: staging.path,
                    overwrite: overwrite
                )
            }
            #else
            try await beginDownload(
                bridge: bridge,
                destination: staging.path,
                overwrite: overwrite
            )
            #endif
            bridge.refresh(.attachments)
            await refreshLocalFileExistence()
        } catch {
            localError = true
        }
    }

    private func beginDownload(
        bridge: AppStateBridge,
        destination: String,
        overwrite: Bool
    ) async throws {
        try await bridge.dispatch(.beginAttachmentDownload(
            session: session,
            attachmentRef: attachmentRef,
            destination: destination,
            fileName: nil,
            overwrite: overwrite,
            mediaType: mediaType,
            name: name
        ))
    }
}
