// Tests for the file-card path of the attachment pipeline.
//
// Core owns the download destination, the filename, the verification and the
// persistent cache; the iOS card only dispatches a manual ensure for the stable
// content key and resolves the transfer Core reports.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Attachment file card download")
@MainActor
struct AttachmentDownloadNamingTests {
    private func makeModel(
        bridge: AppStateBridge?,
        attachmentRef: String = "att-path",
        cacheKey: String = "cache-key-1"
    ) -> AttachmentThumbnailModel {
        AttachmentThumbnailModel(
            bridge: bridge,
            hostId: "host-local",
            sessionId: "session-idle",
            mediaType: "application/pdf",
            name: "reports/2026/q1.pdf",
            size: 5,
            available: true,
            attachmentRef: attachmentRef,
            cacheKey: cacheKey
        )
    }

    @Test("a file card dispatches one manual Core ensure for its content key")
    func fileCardDispatchesManualCoreEnsure() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var dispatched: [AppAction] = []
        bridge.dispatchInterceptor = { action, _ in
            dispatched.append(action)
            return true
        }
        let model = makeModel(bridge: bridge)

        await model.download()

        let action = try #require(dispatched.last)
        guard case .ensureAttachmentCached(
            _,
            let cacheKey,
            let attachmentRef,
            let mediaType,
            let name,
            let size,
            _,
            let manual
        ) = action else {
            Issue.record("expected an EnsureAttachmentCached action, got \(action)")
            return
        }
        #expect(cacheKey == "cache-key-1")
        #expect(attachmentRef == "att-path")
        #expect(mediaType == "application/pdf")
        #expect(name == "reports/2026/q1.pdf")
        #expect(size == 5)
        #expect(manual, "a file card is an explicit request, never an automatic prefetch")
        #expect(model.localError == false)
    }

    @Test("the stable content key addresses the transfer, with the reference as fallback")
    func stableKeyAddressesTheTransfer() {
        #expect(makeModel(bridge: nil).transferKey == "cache-key-1")
        #expect(
            makeModel(bridge: nil, cacheKey: "").transferKey == "att-path",
            "an old Host without a cache key falls back to the occurrence reference"
        )
    }

    @Test("a rejected ensure surfaces a retryable local error")
    func rejectedEnsureSurfacesLocalError() async throws {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "",
          "shell_revoked": true,
          "sessions": []
        }
        """)
        let model = makeModel(bridge: bridge)

        await model.download()

        #expect(model.localError, "a rejected start must not look like a silent success")
        #expect(model.failureMessage != nil)
    }

    @Test("a throwing ensure override leaves the card in the failed state")
    func throwingEnsureOverrideFailsTheCard() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let model = makeModel(bridge: bridge)
        model.ensureOverride = { throw FfiError.App(AppError(code: .invalidInput, retryable: false)) }

        await model.download()

        #expect(model.localError)
        #expect(model.failureMessage != nil)
    }
}
