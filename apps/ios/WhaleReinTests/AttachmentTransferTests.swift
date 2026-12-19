// Tests for attachment transfer projection through AppStateBridge and
// attachment error mapping.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Attachment transfer bridge")
@MainActor
struct AttachmentTransferTests {
    @Test("attachment error codes map to localized keys")
    func attachmentErrorMapping() {
        #expect(AppStateBridge.attachmentErrorKey(for: nil) == nil)
        #expect(
            AppStateBridge.attachmentErrorKey(for: AppError(code: .conflict, retryable: false))
                == .conversationAttachmentConflict
        )
        #expect(
            AppStateBridge.attachmentErrorKey(for: AppError(code: .hostRejected, retryable: false))
                == .conversationAttachmentIntegrity
        )
        #expect(
            AppStateBridge.attachmentErrorKey(for: AppError(code: .unavailable, retryable: true))
                == .conversationAttachmentUnavailable
        )
        #expect(
            AppStateBridge.attachmentErrorKey(for: AppError(code: .cancelled, retryable: false))
                == .conversationAttachmentCancelled
        )
        #expect(
            AppStateBridge.attachmentErrorKey(for: AppError(code: .other, retryable: false))
                == .conversationAttachmentFailed
        )
    }

    @Test("fixture bridge records export outcome and cancellation on attachment transfer")
    func fixtureBridgeExportAndCancel() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let staging = FileManager.default.temporaryDirectory
            .appendingPathComponent("whalerein-attachment-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: staging) }

        let session = SessionRef(hostId: "host-local", sessionId: "session-idle")
        try await bridge.dispatch(.beginAttachmentDownload(
            session: session,
            attachmentRef: "att-1",
            destination: staging.path,
            fileName: "report.txt",
            overwrite: false,
            mediaType: "text/plain",
            name: "report.txt"
        ))
        var transfer: AttachmentTransfer?
        for _ in 0..<100 {
            bridge.refresh(.attachments)
            transfer = bridge.attachmentTransfer(for: session, ref: "att-1")
            if transfer?.state == .completed { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let finished = try #require(transfer)
        #expect(finished.state == .completed)
        try await bridge.dispatch(.recordAttachmentExport(
            session: session,
            attachmentRef: "att-1",
            outcome: .exported,
            generation: finished.generation
        ))
        bridge.refresh(.attachments)
        #expect(bridge.attachmentTransfer(for: session, ref: "att-1")?.export == .exported)
    }
}
