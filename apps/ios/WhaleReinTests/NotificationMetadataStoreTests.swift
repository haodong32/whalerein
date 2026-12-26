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

    func testNewerSchemaLoadsEmptyAndIsReplacedOnNextWrite() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let fileURL = try XCTUnwrap(store.fileURL)
        // A newer client wrote schema v2 with an unknown field. This build must
        // not trust (or silently rewrite) that document.
        let newer = """
        {
          "schemaVersion": 2,
          "hidesTitleOnLockScreen": true,
          "futureField": "unknown",
          "instances": {
            "test-instance": {
              "route-a": {
                "hostId": "host-1",
                "sessionId": "session-1",
                "title": "From newer schema",
                "hostLabel": "MacBook",
                "updatedAt": 1
              }
            }
          }
        }
        """
        try Data(newer.utf8).write(to: fileURL)

        XCTAssertEqual(try store.load().count, 0, "a newer schema must recover as empty")
        XCTAssertNil(try store.entry(forRouteKey: "route-a"))
        XCTAssertFalse(store.hidesTitleOnLockScreen)

        // The next write replaces the foreign document with the current schema.
        try store.upsert(entry(title: "A", updatedAt: 2), for: "route-a")
        let json = try XCTUnwrap(
            try JSONSerialization.jsonObject(with: Data(contentsOf: fileURL)) as? [String: Any]
        )
        XCTAssertEqual(json["schemaVersion"] as? Int, NotificationMetadataStore.schemaVersion)
        XCTAssertNil(json["futureField"])
        XCTAssertEqual(try store.load()["route-a"]?.title, "A")
    }

    func testOlderSchemaLoadsEmpty() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory)
        let fileURL = try XCTUnwrap(store.fileURL)
        let older = """
        {
          "schemaVersion": 0,
          "hidesTitleOnLockScreen": false,
          "instances": {
            "test-instance": {
              "route-a": {
                "hostId": "host-1",
                "sessionId": "session-1",
                "title": "From older schema",
                "hostLabel": "MacBook",
                "updatedAt": 1
              }
            }
          }
        }
        """
        try Data(older.utf8).write(to: fileURL)

        XCTAssertEqual(try store.load().count, 0)
        XCTAssertNil(try store.entry(forRouteKey: "route-a"))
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
        // A nil container must never fall back to the default App Group; it
        // degrades to a no-op store so one channel never leaks into another.
        let store = NotificationMetadataStore(containerURL: nil, instanceId: "instance-a")
        XCTAssertNil(store.fileURL)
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

    func testSyncBatchMergesPreservesNewerTimestampAndSkipsNoOpWrites() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory, instanceId: "cloud-local")
        let nseReader = NotificationTestSupport.makeMetadataStore(
            in: directory,
            instanceId: "notification-service"
        )
        try store.upsert(entry(title: "Existing", updatedAt: 500), for: "route-a")

        try store.syncBatch([
            "route-a": entry(title: "Renamed", updatedAt: 100),
            "route-b": entry(title: "Second", updatedAt: 200),
        ])

        let loadedA = try XCTUnwrap(try nseReader.entry(forRouteKey: "route-a"))
        XCTAssertEqual(loadedA.title, "Renamed")
        XCTAssertEqual(loadedA.updatedAt, 500)
        XCTAssertEqual(try nseReader.entry(forRouteKey: "route-b")?.title, "Second")

        // Repeating the same batch must be a no-op (no file rewrite).
        let fileURL = try XCTUnwrap(store.fileURL)
        let before = try FileManager.default.attributesOfItem(atPath: fileURL.path)[.modificationDate] as? Date
        Thread.sleep(forTimeInterval: 0.05)
        try store.syncBatch([
            "route-a": entry(title: "Renamed", updatedAt: 100),
            "route-b": entry(title: "Second", updatedAt: 200),
        ])
        let after = try FileManager.default.attributesOfItem(atPath: fileURL.path)[.modificationDate] as? Date
        XCTAssertEqual(before, after)
    }

    func testSyncBatchEvictsStaleRouteKeyForSameSessionAndPrunesRemovedHosts() throws {
        let store = NotificationTestSupport.makeMetadataStore(in: directory, instanceId: "cloud-local")
        // Initial cold-start write used hostId-derived route key before fingerprint arrived.
        try store.upsert(
            NotificationMetadataEntry(
                hostId: "host-1",
                sessionId: "session-1",
                title: "Initial",
                workspaceLabel: "whalerein",
                hostLabel: "host-1",
                agentLabel: "DSH",
                updatedAt: 300
            ),
            for: "legacy-hostid-route"
        )
        try store.upsert(
            entry(title: "Removed Host", updatedAt: 400, hostId: "host-removed", sessionId: "session-9"),
            for: "removed-host-route"
        )

        // Alert upsert without workspaceLabel preserves existing workspaceLabel.
        try store.upsert(
            routeKey: "legacy-hostid-route",
            hostId: "host-1",
            sessionId: "session-1",
            title: "Alert Title",
            workspaceLabel: nil,
            hostLabel: "MacBook",
            agentLabel: "DSH"
        )
        XCTAssertEqual(try store.entry(for: "legacy-hostid-route")?.workspaceLabel, "whalerein")

        // Fingerprint-backed syncBatch replaces legacy route key and prunes removed hosts.
        try store.syncBatch(
            [
                "fingerprint-route": NotificationMetadataEntry(
                    hostId: "host-1",
                    sessionId: "session-1",
                    title: "Synced",
                    workspaceLabel: "whalerein",
                    hostLabel: "MacBook",
                    agentLabel: "DSH",
                    updatedAt: 100
                ),
            ],
            evictingRouteKeys: ["legacy-hostid-route"],
            activeHostIds: ["host-1"]
        )

        let loaded = try store.load()
        XCTAssertEqual(loaded.keys.sorted(), ["fingerprint-route"])
        XCTAssertEqual(loaded["fingerprint-route"]?.title, "Synced")
        XCTAssertEqual(loaded["fingerprint-route"]?.workspaceLabel, "whalerein")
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
