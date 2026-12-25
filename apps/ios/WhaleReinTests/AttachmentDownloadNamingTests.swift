// Tests for the local filename chosen for a downloaded attachment.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Attachment download naming")
@MainActor
struct AttachmentDownloadNamingTests {
    @Test("a path-like Source display name never becomes local directories")
    func pathLikeDisplayNameDoesNotCreateLocalDirectories() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("whalerein-attachment-name-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.shellInstanceDirectory = root
        let session = SessionRef(hostId: "host-local", sessionId: "session-idle")
        let reference = "att-path"
        let model = AttachmentThumbnailModel(
            bridge: bridge,
            hostId: session.hostId,
            sessionId: session.sessionId,
            mediaType: "application/pdf",
            name: "reports/2026/q1.pdf",
            size: 5,
            available: true,
            attachmentRef: reference
        )

        await model.download(overwrite: true)

        var transfer: AttachmentTransfer?
        for _ in 0..<100 {
            bridge.refresh(.attachments)
            transfer = bridge.attachmentTransfer(for: session, ref: reference)
            if transfer?.state == .completed || transfer?.state == .failed {
                break
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        let finished = try #require(transfer, "the download must reach a terminal transfer state")
        #expect(finished.state == .completed)
        let path = try #require(finished.localPath)
        let staging = try AppStorageLocations.attachmentStagingDirectory(
            in: root,
            hostId: session.hostId,
            sessionId: session.sessionId
        )
        let destination = staging.appendingPathComponent(
            AppStorageLocations.attachmentSlot(for: reference),
            isDirectory: true
        )
        #expect(
            URL(fileURLWithPath: path).deletingLastPathComponent().standardizedFileURL
                == destination.standardizedFileURL,
            "a Source display name must stay a filename inside the destination: \(path)"
        )
        #expect(!URL(fileURLWithPath: path).lastPathComponent.isEmpty)
    }

    @Test("distinct attachment references cannot share one staging directory")
    func distinctReferencesGetDistinctStagingDirectories() {
        let references = [
            "a-b",
            "a_b",
            "a b",
            String(repeating: "x", count: 80) + "-one",
            String(repeating: "x", count: 80) + "_two",
        ]
        let slots = references.map { AppStorageLocations.attachmentSlot(for: $0) }
        #expect(Set(slots).count == references.count)
        #expect(slots.allSatisfy { !$0.isEmpty && $0.count == 64 })
    }

    @Test("a revoked attachment download start reports the access failure")
    func revokedAttachmentDownloadReportsAccessFailure() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("whalerein-attachment-revoked-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "",
          "shell_revoked": true,
          "sessions": []
        }
        """)
        bridge.shellInstanceDirectory = root
        let model = AttachmentThumbnailModel(
            bridge: bridge,
            hostId: "host-local",
            sessionId: "session-idle",
            mediaType: "application/pdf",
            name: "report.pdf",
            size: 5,
            available: true,
            attachmentRef: "att-revoked"
        )
        model.beginDownloadOverride = {
            try await bridge.dispatch(.refreshShell)
        }

        await model.download(overwrite: true)
        for _ in 0..<100 where bridge.shell?.access != AccessState.revoked {
            try? await Task.sleep(for: .milliseconds(10))
        }

        #expect(bridge.shell?.access == AccessState.revoked)
    }
}
