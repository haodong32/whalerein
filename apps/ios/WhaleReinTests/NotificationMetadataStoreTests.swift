// App Group metadata index: round-trip, bounded LRU trim, instance scoping,
// corrupt-file recovery, atomic protected writes and removeAll.

import Foundation
import XCTest
@testable import WhaleRein

final class NotificationMetadataStoreTests: XCTestCase {
    private var directory: URL!

    override func setUpWithError() throws {
        directory = try NotificationTestSupport.makeDirectory()
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: directory)
        directory = nil
    }

    private func entry(
        title: String,
        updatedAt: TimeInterval,
        hostId: String = "host-1",
        sessionId: String = "session-1"
    ) -> NotificationMetadataEntry {
        NotificationMetadataEntry(
            hostId: hostId,
            sessionId: sessionId,
            title: title,
            workspaceLabel: "whalerein",
            hostLabel: "MacBook",
            agentLabel: "DSH",
            updatedAt: updatedAt
        )
    }

    func testUpsertRoundTripsAllFields() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        try store.upsert(
            routeKey: "route-a",
            hostId: "host-1",
            sessionId: "session-1",
            title: "Fix the build",
            workspaceLabel: "whalerein",
            hostLabel: "MacBook",
            agentLabel: "DSH"
        )

        let loaded = try store.load()
        let stored = try XCTUnwrap(loaded["route-a"])
        XCTAssertEqual(stored.hostId, "host-1")
        XCTAssertEqual(stored.sessionId, "session-1")
        XCTAssertEqual(stored.title, "Fix the build")
        XCTAssertEqual(stored.workspaceLabel, "whalerein")
        XCTAssertEqual(stored.hostLabel, "MacBook")
        XCTAssertEqual(stored.agentLabel, "DSH")
        XCTAssertEqual(stored.updatedAt, 1_700_000_000)
    }

    func testWriteIsAtomicAndLeavesValidJSON() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let fileURL = try XCTUnwrap(store.fileURL)
        try store.upsert(entry(title: "A", updatedAt: 1), for: "route-a")
        try store.upsert(entry(title: "B", updatedAt: 2), for: "route-b")

        let data = try Data(contentsOf: fileURL)
        let json = try XCTUnwrap(
            try JSONSerialization.jsonObject(with: data) as? [String: Any]
        )
        XCTAssertEqual(json["schemaVersion"] as? Int, NotificationMetadataStore.schemaVersion)
        let instances = try XCTUnwrap(json["instances"] as? [String: Any])
        let scoped = try XCTUnwrap(instances["test-instance"] as? [String: Any])
        XCTAssertEqual(scoped.count, 2)
    }

    func testBoundedLRUTrimKeepsNewestEntries() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let total = NotificationMetadataStore.maximumEntriesPerInstance + 5
        for index in 0..<total {
            try store.upsert(
                entry(title: "entry-\(index)", updatedAt: TimeInterval(index)),
                for: "route-\(index)"
            )
        }

        let loaded = try store.load()
        XCTAssertEqual(loaded.count, NotificationMetadataStore.maximumEntriesPerInstance)
        for index in 0..<5 {
            XCTAssertNil(loaded["route-\(index)"], "oldest entry \(index) must be trimmed")
        }
        for index in 5..<total {
            XCTAssertNotNil(loaded["route-\(index)"])
        }
    }

    func testInstanceScopingIsolatesEntries() throws {
        let first = NotificationMetadataStore(containerURL: directory, instanceId: "instance-a")
        let second = NotificationMetadataStore(containerURL: directory, instanceId: "instance-b")
        try first.upsert(entry(title: "A", updatedAt: 1), for: "route-a")
        try second.upsert(entry(title: "B", updatedAt: 1), for: "route-b")

        XCTAssertEqual(try first.load().keys.sorted(), ["route-a"])
        XCTAssertEqual(try second.load().keys.sorted(), ["route-b"])

        try first.removeAll()
        XCTAssertEqual(try first.load().count, 0)
        XCTAssertEqual(try second.load().keys.sorted(), ["route-b"])
    }

    func testCorruptFileLoadsEmptyAndIsReplacedOnNextWrite() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let fileURL = try XCTUnwrap(store.fileURL)
        try Data("not json".utf8).write(to: fileURL)

        XCTAssertEqual(try store.load().count, 0)
        try store.upsert(entry(title: "A", updatedAt: 1), for: "route-a")
        XCTAssertEqual(try store.load().keys.sorted(), ["route-a"])
        let data = try Data(contentsOf: fileURL)
        XCTAssertNotNil(try JSONSerialization.jsonObject(with: data))
    }

    func testRemoveSingleRouteAndRemoveAll() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        try store.upsert(entry(title: "A", updatedAt: 1), for: "route-a")
        try store.upsert(entry(title: "B", updatedAt: 2), for: "route-b")

        try store.remove(routeKey: "route-a")
        XCTAssertEqual(try store.load().keys.sorted(), ["route-b"])

        try store.removeAll()
        XCTAssertEqual(try store.load().count, 0)
    }

    func testHidesTitlePreferencePersistsAcrossInstances() throws {
        let first = NotificationMetadataStore(containerURL: directory, instanceId: "instance-a")
        XCTAssertFalse(first.hidesTitleOnLockScreen)
        first.hidesTitleOnLockScreen = true

        let second = NotificationMetadataStore(containerURL: directory, instanceId: "instance-b")
        XCTAssertTrue(second.hidesTitleOnLockScreen)

        // removeAll clears entries but not the device-wide privacy preference.
        try second.removeAll()
        XCTAssertTrue(second.hidesTitleOnLockScreen)
    }

    func testNoContainerDegradesToEmptyNoOpStore() throws {
        // A nil container with no App Group resolves to the default group; when
        // that is unavailable (Catalyst/unit tests) reads are empty and writes
        // are ignored without throwing.
        let store = NotificationMetadataStore(containerURL: nil, instanceId: "instance-a")
        guard store.fileURL == nil else {
            throw XCTSkip("An App Group container is available in this test host")
        }
        XCTAssertEqual(try store.load().count, 0)
        XCTAssertNoThrow(try store.upsert(entry(title: "A", updatedAt: 1), for: "route-a"))
        XCTAssertEqual(try store.load().count, 0)
    }

    func testCrossBucketLookupPrefersActiveInstanceDeterministically() throws {
        let storeA = NotificationTestSupport.makeMetadataStore(in: directory, instanceId: "instance-a")
        let storeB = NotificationTestSupport.makeMetadataStore(in: directory, instanceId: "instance-b")
        let nseReader = NotificationTestSupport.makeMetadataStore(
            in: directory,
            instanceId: "notification-service"
        )

        try storeA.upsert(entry(title: "From A", updatedAt: 200), for: "shared-route")
        try storeB.upsert(entry(title: "From B", updatedAt: 100), for: "shared-route")

        // B wrote last, so activeInstanceId points to B and NSE resolves B's title.
        XCTAssertEqual(try nseReader.entry(forRouteKey: "shared-route")?.title, "From B")

        // Removing B's bucket leaves A as the deterministic fallback.
        try storeB.removeAll()
        XCTAssertEqual(try nseReader.entry(forRouteKey: "shared-route")?.title, "From A")
    }

    func testFileProtectionAttributeIsRequested() throws {
        // The simulator does not report file-protection attributes back, so the
        // assertion only runs on a real device.
        #if targetEnvironment(simulator)
        throw XCTSkip("File protection is not reported by the simulator filesystem")
        #else
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let fileURL = try XCTUnwrap(store.fileURL)
        try store.upsert(entry(title: "A", updatedAt: 1), for: "route-a")
        let attributes = try FileManager.default.attributesOfItem(atPath: fileURL.path)
        XCTAssertEqual(
            attributes[.protectionKey] as? FileProtectionType,
            .completeUntilFirstUserAuthentication
        )
        #endif
    }
}
