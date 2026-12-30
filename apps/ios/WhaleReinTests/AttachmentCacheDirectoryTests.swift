// The attachment cache lives under purgeable Caches and must be created with
// complete data protection before Core writes verified bytes into it.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Attachment cache directory")
struct AttachmentCacheDirectoryTests {
    @Test func preparation_creates_the_purgeable_instance_directory() throws {
        let fileManager = FileManager.default
        let url = try AppStorageLocations.prepareAttachmentCacheDirectory(instanceId: "standalone")
        defer {
            // Leave the production simulator path clean for the next run.
            try? fileManager.removeItem(at: url.deletingLastPathComponent())
        }
        #expect(fileManager.fileExists(atPath: url.path))
        #expect(url.lastPathComponent == "attachments")
        #expect(url.deletingLastPathComponent().lastPathComponent == "standalone")
        #expect(
            url.deletingLastPathComponent().deletingLastPathComponent().lastPathComponent
                == AppStorageLocations.dataDirectoryName
        )
        #expect(
            url.path.contains("/Library/Caches/"),
            "verified bytes must live in Caches so iOS can reclaim them"
        )
        // Idempotent: opening the app again reuses the same directory.
        let again = try AppStorageLocations.prepareAttachmentCacheDirectory(instanceId: "standalone")
        #expect(again == url)
    }

    @Test func pruning_removes_caches_of_removed_instances() throws {
        let fileManager = FileManager.default
        let kept = try AppStorageLocations.prepareAttachmentCacheDirectory(instanceId: "standalone")
        let removed = try AppStorageLocations.prepareAttachmentCacheDirectory(
            instanceId: "instance-removed-\(UUID().uuidString)"
        )
        defer {
            try? fileManager.removeItem(at: kept.deletingLastPathComponent())
            try? fileManager.removeItem(at: removed.deletingLastPathComponent())
        }
        AppStorageLocations.pruneAttachmentCacheDirectories(keeping: ["standalone"])
        #expect(fileManager.fileExists(atPath: kept.path))
        #expect(
            !fileManager.fileExists(atPath: removed.deletingLastPathComponent().path),
            "an instance removed from the app document must not keep verified bytes"
        )
    }
}
