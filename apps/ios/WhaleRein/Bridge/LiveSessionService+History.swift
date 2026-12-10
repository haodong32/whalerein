// Verified attachment transfers over the shared projection. No download
// semantics are reimplemented here.

import Foundation
import WhaleReinMobile

extension LiveSessionService: AttachmentTransferService {
    func beginAttachmentDownload(_ request: AttachmentDownloadRequest) async throws -> String {
        try await dispatchAppState(.beginAttachmentDownload(
            session: SessionRef(
                hostId: request.hostId,
                sessionId: request.sessionId
            ),
            attachmentRef: request.attachmentRef,
            destination: request.destination.path,
            fileName: request.fileName,
            overwrite: request.overwrite,
            mediaType: request.mediaType,
            name: request.displayName
        ))
        return request.attachmentRef
    }

    func takeAttachmentResult(
        _ downloadId: String,
        waitMs: UInt64
    ) async throws -> AttachmentTransferSnapshot {
        try await dispatchAppState(.attachmentTransfer(
            attachmentRef: downloadId,
            timeoutMs: min(waitMs, 30_000)
        ))
        let bridge = try requireAppState()
        bridge.refresh(.attachments)
        guard let transfer = bridge.attachments?.transfers
            .first(where: { $0.attachmentRef == downloadId }) else {
            throw SessionServiceError(.unavailable)
        }
        return Self.map(attachmentTransfer: transfer)
    }

    func cancelAttachmentDownload(_ downloadId: String) async {
        try? await dispatchAppState(.cancelAttachment(attachmentRef: downloadId))
    }
}

extension LiveSessionService {
    static func map(
        attachmentTransfer transfer: AttachmentTransfer
    ) -> AttachmentTransferSnapshot {
        AttachmentTransferSnapshot(
            downloadId: transfer.attachmentRef,
            status: {
                switch transfer.state {
                case .completed: return .succeeded
                case .failed: return .failed
                case .cancelled: return .cancelled
                default: return .running
                }
            }(),
            progress: AttachmentDownloadProgress(
                received: Int64(transfer.received),
                total: Int64(transfer.total)
            ),
            download: transfer.result.map { result in
                AttachmentDownload(
                    url: URL(fileURLWithPath: result.path),
                    name: result.name,
                    bytes: Int64(result.bytes),
                    sha256: result.sha256,
                    mediaType: result.mediaType,
                    verified: result.verified
                )
            },
            errorCode: transfer.error.map(LiveSessionService.appErrorCode)
        )
    }
}
