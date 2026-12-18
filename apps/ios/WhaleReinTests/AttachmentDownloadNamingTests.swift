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
        bridge.dataDirectory = root
        let session = SessionRef(hostId: "host-local", sessionId: "session-idle")
        let reference = "att-path"
        let view = AttachmentBlockView(
            bridge: bridge,
            mediaType: "application/pdf",
            name: "reports/2026/q1.pdf",
            size: 5,
            available: true,
            attachmentRef: reference,
            hostId: session.hostId,
            sessionId: session.sessionId
        )

        await view.download(overwrite: true)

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
        let destination = staging.appendingPathComponent("att_path", isDirectory: true)
        #expect(
            URL(fileURLWithPath: path).deletingLastPathComponent().standardizedFileURL
                == destination.standardizedFileURL,
            "a Source display name must stay a filename inside the destination: \(path)"
        )
        #expect(!URL(fileURLWithPath: path).lastPathComponent.isEmpty)
    }
}
